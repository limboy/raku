//! The native view that shows a simulator's screen.
//!
//! Frames go from the XPC queue to a layer without passing through GPUI, so
//! an animating simulator never redraws the window. The view only displays:
//! clicks and keys fall through to GPUI, which owns focus.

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

pub struct SimulatorHost {
    view: Retained<SimulatorScreenView>,
    parent: Retained<NSView>,
    frames: Arc<FrameState>,
    last_layout: Cell<Option<(Rect, Orientation)>>,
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
        let layer = CALayer::new();
        if let Some(root) = view.layer() {
            root.addSublayer(&layer);
        }
        parent.addSubview(&view);
        lower_below_scene_overlay(&view);
        Self {
            view,
            parent: parent.retain(),
            frames: Arc::new(FrameState {
                layer: MainLayer(ManuallyDrop::new(layer)),
                next: Mutex::default(),
                scheduled: AtomicBool::new(false),
            }),
            last_layout: Cell::new(None),
            visible: Cell::new(false),
            occlusion_observer: RefCell::new(None),
        }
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

    /// Places the picture. Does nothing when neither value changed, so it is
    /// free to call every frame.
    pub fn set_layout(&self, rect: Rect, orientation: Orientation) {
        if self.last_layout.get() == Some((rect, orientation)) {
            return;
        }
        self.last_layout.set(Some((rect, orientation)));
        let y = if self.parent.isFlipped() {
            rect.y
        } else {
            self.parent.frame().size.height - rect.y - rect.height
        };
        let layer = &self.frames.layer.0;
        without_animation(|| {
            self.view.setFrame(CGRect::new(
                CGPoint::new(rect.x, y),
                CGSize::new(rect.width, rect.height),
            ));
            let size = if orientation.is_landscape() {
                CGSize::new(rect.height, rect.width)
            } else {
                CGSize::new(rect.width, rect.height)
            };
            layer.setBounds(CGRect::new(CGPoint::new(0.0, 0.0), size));
            layer.setPosition(CGPoint::new(rect.width / 2.0, rect.height / 2.0));
            layer.setAffineTransform(rotation(orientation));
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
