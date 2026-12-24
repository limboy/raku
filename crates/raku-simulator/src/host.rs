//! The native view that shows a simulator's screen and optional device bezel.
//!
//! Frames go from the XPC queue to a layer without passing through GPUI, so
//! an animating simulator never redraws the window. The view only displays:
//! clicks and keys fall through to GPUI, which owns focus and hit-testing.

use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSView, NSWindow, NSWindowDidChangeOcclusionStateNotification,
    NSWindowOcclusionState, NSWindowOrderingMode,
};
use objc2_core_foundation::{CGAffineTransform, CGPoint, CGRect, CGSize};
use objc2_foundation::{NSNotification, NSNotificationCenter};
use objc2_quartz_core::{CALayer, CATransaction};
use parking_lot::Mutex;
use raku_simulator_service::Orientation;
use raku_simulator_service::xpc::Surface;

use crate::chrome::RasterizedChrome;

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    struct SimulatorScreenView;

    impl SimulatorScreenView {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _point: CGPoint) -> *mut NSView {
            std::ptr::null_mut()
        }
    }

    unsafe impl NSObjectProtocol for SimulatorScreenView {}
);

/// Only touched on the main thread, but reachable from the XPC queue.
struct MainLayer(ManuallyDrop<Retained<CALayer>>);
unsafe impl Send for MainLayer {}
unsafe impl Sync for MainLayer {}

impl Drop for MainLayer {
    fn drop(&mut self) {
        // A frame still being delivered can hold the last reference.
        struct Last(#[allow(dead_code)] Retained<CALayer>);
        unsafe impl Send for Last {}
        let last = Last(unsafe { ManuallyDrop::take(&mut self.0) });
        if MainThreadMarker::new().is_none() {
            dispatch_main(move || drop(last));
        }
    }
}

struct FrameState {
    layer: MainLayer,
    next: Mutex<Next>,
    scheduled: AtomicBool,
}

#[derive(Default)]
struct Next {
    /// The connection whose surfaces are wanted.
    source: u64,
    /// The surface to show next. `Some` only until the layer has it.
    surface: Option<Surface>,
}

/// Delivers frames from any thread. Frames that arrive while an update is
/// already waiting for the main thread are merged into it.
#[derive(Clone)]
pub struct FrameSink {
    state: Arc<FrameState>,
    source: u64,
}

impl FrameSink {
    pub fn show(&self, surface: Surface) {
        {
            let mut next = self.state.next.lock();
            if next.source != self.source {
                return;
            }
            next.surface = Some(surface);
        }
        self.schedule();
    }

    /// The surface already shown has new pixels.
    pub fn damaged(&self) {
        self.schedule();
    }

    fn schedule(&self) {
        if self.state.scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let state = self.state.clone();
        dispatch_main(move || state.update());
    }
}

impl FrameState {
    fn update(&self) {
        self.scheduled.store(false, Ordering::Release);
        let layer: &CALayer = &self.layer.0;
        let next = self.next.lock().surface.take();
        without_animation(|| unsafe {
            if let Some(surface) = next {
                // An IOSurface is a valid layer content object.
                layer.setContents(Some(&*surface.as_ptr().cast::<AnyObject>()));
            } else if layer.respondsToSelector(sel!(setContentsChanged)) {
                // The simulator draws into the same surface every frame, and
                // assigning an unchanged object is ignored.
                let _: () = msg_send![layer, setContentsChanged];
            } else if let Some(contents) = layer.contents() {
                layer.setContents(None);
                layer.setContents(Some(&contents));
            }
        });
    }
}

fn without_animation(update: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    update();
    CATransaction::commit();
}

fn dispatch_main(work: impl FnOnce() + Send + 'static) {
    #[repr(C)]
    struct MainQueue {
        _private: [u8; 0],
    }
    unsafe extern "C" {
        static _dispatch_main_q: MainQueue;
        fn dispatch_async_f(
            queue: *const MainQueue,
            context: *mut std::ffi::c_void,
            work: extern "C" fn(*mut std::ffi::c_void),
        );
    }
    type Work = Box<dyn FnOnce() + Send>;
    extern "C" fn run(context: *mut std::ffi::c_void) {
        let work = unsafe { Box::from_raw(context.cast::<Work>()) };
        work();
    }
    let work: Box<Work> = Box::new(Box::new(work));
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, Box::into_raw(work).cast(), run) };
}

/// Position and size in window points, measured from the top left.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct LayoutKey {
    parent_height: f64,
    viewport: Rect,
    outer: Rect,
    orientation: Orientation,
    scale: f64,
    show_bezel: bool,
    hovered_button: Option<usize>,
    pressed_button: Option<usize>,
    chrome_ptr: usize,
}

struct ButtonLayer {
    index: usize,
    layer: Retained<CALayer>,
}

struct ChromeLayers {
    raster: Arc<RasterizedChrome>,
    bezel: Retained<CALayer>,
    buttons: Vec<ButtonLayer>,
}

pub struct SimulatorHost {
    view: Retained<SimulatorScreenView>,
    parent: Retained<NSView>,
    container: Retained<CALayer>,
    frames: Arc<FrameState>,
    chrome: RefCell<Option<ChromeLayers>>,
    last_layout: Cell<Option<LayoutKey>>,
    visible: Cell<bool>,
    occlusion_observer: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
}

impl SimulatorHost {
    pub fn new(parent: &NSView, mtm: MainThreadMarker) -> Self {
        let zero = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
        let view: Retained<SimulatorScreenView> =
            unsafe { msg_send![SimulatorScreenView::alloc(mtm), initWithFrame: zero] };
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        view.setWantsLayer(true);
        view.setHidden(true);
        let container = CALayer::new();
        let screen_layer = CALayer::new();
        if let Some(root) = view.layer() {
            root.setMasksToBounds(true);
            root.addSublayer(&container);
        }
        container.addSublayer(&screen_layer);
        parent.addSubview(&view);
        lower_below_scene_overlay(&view);
        Self {
            view,
            parent: parent.retain(),
            container,
            frames: Arc::new(FrameState {
                layer: MainLayer(ManuallyDrop::new(screen_layer)),
                next: Mutex::default(),
                scheduled: AtomicBool::new(false),
            }),
            chrome: RefCell::new(None),
            last_layout: Cell::new(None),
            visible: Cell::new(false),
            occlusion_observer: RefCell::new(None),
        }
    }

    /// Display backing scale factor (e.g. 2.0 on Retina).
    pub fn backing_scale_factor(&self) -> f64 {
        self.parent
            .window()
            .map_or(2.0, |window| window.backingScaleFactor())
            .max(1.0)
    }

    /// Where a new connection delivers its picture. Earlier sinks stop working.
    pub fn frames(&self) -> FrameSink {
        let mut next = self.frames.next.lock();
        next.source += 1;
        next.surface = None;
        FrameSink {
            state: self.frames.clone(),
            source: next.source,
        }
    }

    /// Installs or clears pre-rasterized bezel and hardware button layers.
    pub fn set_chrome(&self, raster: Option<Arc<RasterizedChrome>>) {
        let current_ptr = self
            .chrome
            .borrow()
            .as_ref()
            .map_or(0, |c| Arc::as_ptr(&c.raster) as usize);
        let next_ptr = raster.as_ref().map_or(0, |r| Arc::as_ptr(r) as usize);
        if current_ptr == next_ptr {
            return;
        }
        let scale = self.backing_scale_factor();
        without_animation(|| {
            if let Some(old) = self.chrome.borrow_mut().take() {
                old.bezel.removeFromSuperlayer();
                for button in old.buttons {
                    button.layer.removeFromSuperlayer();
                }
            }
            let Some(raster) = raster else {
                return;
            };
            let screen_layer: &CALayer = &self.frames.layer.0;
            let bezel = CALayer::new();
            bezel.setContentsScale(scale);
            unsafe {
                bezel.setContents(Some(&*raster.bezel.as_ptr().cast::<AnyObject>()));
            }
            // Bezel sits directly behind the live IOSurface screen.
            self.container
                .insertSublayer_below(&bezel, Some(screen_layer));

            let mut buttons = Vec::with_capacity(raster.chrome.buttons.len());
            for (index, button) in raster.chrome.buttons.iter().enumerate() {
                let layer = CALayer::new();
                layer.setContentsScale(scale);
                if let Some((normal, _)) = raster.buttons.get(index) {
                    unsafe {
                        layer.setContents(Some(&*normal.as_ptr().cast::<AnyObject>()));
                    }
                }
                if button.on_top {
                    self.container
                        .insertSublayer_above(&layer, Some(screen_layer));
                } else {
                    self.container.insertSublayer_below(&layer, Some(&bezel));
                }
                buttons.push(ButtonLayer { index, layer });
            }
            *self.chrome.borrow_mut() = Some(ChromeLayers {
                raster,
                bezel,
                buttons,
            });
        });
        self.last_layout.set(None);
    }

    /// Places the viewport, bezel, screen, and hardware buttons. Does nothing
    /// when nothing changed, so it is free to call every frame.
    #[allow(clippy::too_many_arguments)]
    pub fn set_layout(
        &self,
        viewport: Rect,
        outer: Rect,
        orientation: Orientation,
        scale: f64,
        show_bezel: bool,
        hovered_button: Option<usize>,
        pressed_button: Option<usize>,
    ) {
        let parent_height = self.parent.frame().size.height;
        let chrome_ptr = self
            .chrome
            .borrow()
            .as_ref()
            .map_or(0, |c| Arc::as_ptr(&c.raster) as usize);
        let key = LayoutKey {
            parent_height,
            viewport,
            outer,
            orientation,
            scale,
            show_bezel,
            hovered_button,
            pressed_button,
            chrome_ptr,
        };
        if self.last_layout.get() == Some(key) {
            return;
        }
        self.last_layout.set(Some(key));

        let view_y = if self.parent.isFlipped() {
            viewport.y
        } else {
            parent_height - viewport.y - viewport.height
        };
        let screen_layer: &CALayer = &self.frames.layer.0;
        let chrome_ref = self.chrome.borrow();
        let active_chrome = chrome_ref.as_ref().filter(|_| show_bezel);

        without_animation(|| {
            self.view.setFrame(CGRect::new(
                CGPoint::new(viewport.x, view_y),
                CGSize::new(viewport.width.max(0.0), viewport.height.max(0.0)),
            ));

            // Portrait dimensions of the rotated container.
            let (cw, ch) = if orientation.is_landscape() {
                (outer.height, outer.width)
            } else {
                (outer.width, outer.height)
            };
            let cx = (outer.x - viewport.x) + outer.width / 2.0;
            let cy = viewport.height - ((outer.y - viewport.y) + outer.height / 2.0);
            self.container.setBounds(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(cw.max(0.0), ch.max(0.0)),
            ));
            self.container.setPosition(CGPoint::new(cx, cy));
            self.container.setAffineTransform(rotation(orientation));

            if let Some(chrome_layers) = active_chrome {
                let geom = chrome_layers.raster.chrome.geometry(
                    chrome_layers.raster.screen_points.0,
                    chrome_layers.raster.screen_points.1,
                );
                let place = |r: Rect| -> CGRect {
                    CGRect::new(
                        CGPoint::new(r.x * scale, ch - (r.y + r.height) * scale),
                        CGSize::new(r.width * scale, r.height * scale),
                    )
                };
                chrome_layers.bezel.setHidden(false);
                chrome_layers.bezel.setFrame(place(geom.bezel_rect));
                screen_layer.setFrame(place(geom.screen_rect));

                for btn in &chrome_layers.buttons {
                    btn.layer.setHidden(false);
                    let is_pressed = pressed_button == Some(btn.index);
                    let is_hovered = hovered_button == Some(btn.index);
                    let rect = if is_hovered || is_pressed {
                        geom.button_rects_rollover[btn.index]
                    } else {
                        geom.button_rects_normal[btn.index]
                    };
                    btn.layer.setFrame(place(rect));
                    if let Some((normal, down)) = chrome_layers.raster.buttons.get(btn.index) {
                        let image = if is_pressed {
                            down.as_ref().unwrap_or(normal)
                        } else {
                            normal
                        };
                        unsafe {
                            btn.layer
                                .setContents(Some(&*image.as_ptr().cast::<AnyObject>()));
                        }
                    }
                }
            } else {
                if let Some(chrome_layers) = chrome_ref.as_ref() {
                    chrome_layers.bezel.setHidden(true);
                    for btn in &chrome_layers.buttons {
                        btn.layer.setHidden(true);
                    }
                }
                screen_layer.setFrame(CGRect::new(
                    CGPoint::new(0.0, 0.0),
                    CGSize::new(cw.max(0.0), ch.max(0.0)),
                ));
            }
        });
    }

    pub fn set_visible(&self, visible: bool) {
        if self.visible.replace(visible) != visible {
            self.view.setHidden(!visible);
        }
    }

    /// Forgets the last picture and ignores anything its connection still
    /// delivers, so a different device never flashes it.
    pub fn clear(&self) {
        {
            let mut next = self.frames.next.lock();
            next.source += 1;
            next.surface = None;
        }
        without_animation(|| unsafe { self.frames.layer.0.setContents(None) });
    }

    /// Whether macOS is showing any part of the window.
    pub fn window_is_showing(&self) -> bool {
        self.parent
            .window()
            .is_none_or(|window| is_showing(&window))
    }

    /// Calls `changed` whenever the window becomes fully covered or visible.
    pub fn observe_occlusion(&self, changed: impl Fn(bool) + 'static) {
        let Some(window) = self.parent.window() else {
            return;
        };
        let observed = window.clone();
        let block = RcBlock::new(move |_: NonNull<NSNotification>| changed(is_showing(&observed)));
        let observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NSWindowDidChangeOcclusionStateNotification),
                Some(&window),
                None,
                &block,
            )
        };
        self.stop_observing();
        *self.occlusion_observer.borrow_mut() = Some(observer);
    }

    fn stop_observing(&self) {
        if let Some(observer) = self.occlusion_observer.borrow_mut().take() {
            unsafe {
                NSNotificationCenter::defaultCenter().removeObserver((*observer).as_ref());
            }
        }
    }
}

impl Drop for SimulatorHost {
    fn drop(&mut self) {
        self.stop_observing();
        self.view.removeFromSuperview();
    }
}

fn is_showing(window: &NSWindow) -> bool {
    window
        .occlusionState()
        .contains(NSWindowOcclusionState::Visible)
}

/// Turns the portrait framebuffer upright. Layer angles run counterclockwise.
fn rotation(orientation: Orientation) -> CGAffineTransform {
    let (sin, cos) = match orientation {
        Orientation::Portrait => (0.0, 1.0),
        Orientation::UpsideDown => (0.0, -1.0),
        Orientation::LandscapeLeft => (-1.0, 0.0),
        Orientation::LandscapeRight => (1.0, 0.0),
    };
    CGAffineTransform {
        a: cos,
        b: sin,
        c: -sin,
        d: cos,
        tx: 0.0,
        ty: 0.0,
    }
}

/// Keeps GPUI's menus above the picture. See the same step in
/// `raku-browser`'s host.
fn lower_below_scene_overlay(view: &NSView) {
    let Some(superview) = (unsafe { view.superview() }) else {
        return;
    };
    for sibling in superview.subviews().to_vec() {
        if sibling.class().name() == c"GPUIOverlayView" {
            superview.addSubview_positioned_relativeTo(
                view,
                NSWindowOrderingMode::Below,
                Some(&sibling),
            );
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layer must turn the same way taps are mapped, or landscape taps
    /// land in the wrong place.
    #[test]
    fn rotation_agrees_with_tap_mapping() {
        for orientation in [
            Orientation::Portrait,
            Orientation::UpsideDown,
            Orientation::LandscapeLeft,
            Orientation::LandscapeRight,
        ] {
            for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.2, 0.7)] {
                let (x, y) = orientation.to_framebuffer(u, v);
                // Framebuffer offset from the center, with y pointing up.
                let (dx, dy) = (x - 0.5, 0.5 - y);
                let turn = rotation(orientation);
                let shown = (
                    turn.a * dx + turn.c * dy + 0.5,
                    0.5 - (turn.b * dx + turn.d * dy),
                );
                assert!(
                    (shown.0 - u).abs() < 1e-9 && (shown.1 - v).abs() < 1e-9,
                    "{orientation:?} shows ({u}, {v}) at {shown:?}"
                );
            }
        }
    }
}
