//! Elastic overscroll for GPUI scroll surfaces, modelled on `NSScrollView`.
//!
//! GPUI clamps scrolling at both ends. [`bounce`] wraps a scrollable element
//! and shifts it while a trackpad gesture pushes past an end. Only the painted
//! position moves: the surface's own offset stays clamped, so tail following,
//! virtualization, and the scrollbar never see the stretch.
//!
//! At rest this costs one hitbox and two listeners. While springing back it
//! redraws the owning view once per frame, as scrolling does.

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, ContentMask, DispatchPhase, Element, ElementId, GlobalElementId,
    Hitbox, HitboxBehavior, InspectorElementId, IntoElement, LayoutId, MouseMoveEvent, Pixels,
    ScrollWheelEvent, TouchPhase, Window, point, px,
};

use super::scrollbar::{Scrollable, ScrollbarState};

/// How closely the content follows the fingers at the start of a stretch.
/// Lower is stiffer.
const FOLLOW: f32 = 0.12;
/// Decay rate of the spring, per second. Higher settles sooner.
const SPRING_RATE: f32 = 12.5;
/// How much of the arrival speed carries content past the edge.
const SPRING_CARRY: f32 = 0.31;
/// Fastest arrival speed the spring honors, in pixels per second.
const MAX_VELOCITY: f32 = 8_000.0;
/// Below this distance the content is home, in pixels.
const SETTLED: f32 = 0.5;
/// Momentum events arrive every frame, so a longer gap means that the next
/// unphased event belongs to a different device.
const MOMENTUM_GAP: Duration = Duration::from_millis(150);
/// A pointer that moves this long after the last wheel event proves that the
/// fingers are no longer scrolling, even if their lift was never reported.
const LOST_LIFT: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Gesture {
    /// No trackpad gesture. Unphased events are a wheel, which never bounces.
    #[default]
    None,
    /// Fingers are on the trackpad.
    Touching,
    /// Fingers lifted; macOS keeps sending decaying deltas. GPUI reports those
    /// as plain moves, so the preceding lift is what identifies them.
    Momentum {
        /// The spring took over, so the rest of the momentum is discarded.
        spent: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Stretch {
    #[default]
    None,
    /// Held by the fingers, which have travelled this far past the edge.
    Held { travel: f32 },
    /// Returning to the edge.
    Spring {
        from: f32,
        velocity: f32,
        started: Instant,
    },
}

/// Overscroll state of one surface. Positive distances move content down.
#[derive(Debug, Default)]
pub(super) struct Bounce {
    gesture: Gesture,
    stretch: Stretch,
    /// Speed of the latest wheel event, in pixels per second.
    velocity: f32,
    last_event: Option<Instant>,
}

/// Resistance: starts at `FOLLOW` and never reaches the viewport height.
fn resist(travel: f32, viewport: f32) -> f32 {
    let pull = travel.abs() * FOLLOW;
    travel.signum() * pull * viewport / (viewport + pull)
}

/// Inverse of [`resist`], so fingers can catch content mid-spring.
fn unresist(distance: f32, viewport: f32) -> f32 {
    let distance = distance.clamp(-0.9 * viewport, 0.9 * viewport);
    distance * viewport / (FOLLOW * (viewport - distance.abs()))
}

impl Bounce {
    fn distance(&self, viewport: f32, now: Instant) -> f32 {
        match self.stretch {
            Stretch::None => 0.0,
            Stretch::Held { .. } if viewport <= 0.0 => 0.0,
            Stretch::Held { travel } => resist(travel, viewport),
            Stretch::Spring {
                from,
                velocity,
                started,
            } => {
                let elapsed = now.saturating_duration_since(started).as_secs_f32();
                let distance =
                    (from + velocity * SPRING_CARRY * elapsed) * (-SPRING_RATE * elapsed).exp();
                let crossed = from * distance < 0.0;
                let arrived = elapsed * SPRING_RATE > 1.0 && distance.abs() < SETTLED;
                if crossed || arrived { 0.0 } else { distance }
            }
        }
    }

    /// Advance to `now`, returning how far to shift the content and whether
    /// another frame is needed.
    fn frame(&mut self, viewport: f32, now: Instant) -> (f32, bool) {
        let distance = self.distance(viewport, now);
        if let Stretch::Spring { started, .. } = self.stretch
            && distance == 0.0
            && now > started
        {
            self.stretch = Stretch::None;
        }
        (distance, matches!(self.stretch, Stretch::Spring { .. }))
    }

    fn spring(&mut self, from: f32, velocity: f32, now: Instant) {
        // Speed toward the edge would snap the content home in a frame or two.
        let velocity = if from * velocity < 0.0 { 0.0 } else { velocity };
        self.stretch = Stretch::Spring {
            from,
            velocity: velocity.clamp(-MAX_VELOCITY, MAX_VELOCITY),
            started: now,
        };
    }

    /// Let go of a held stretch.
    fn release(&mut self, velocity: f32, viewport: f32, now: Instant) {
        if matches!(self.stretch, Stretch::Held { .. }) {
            self.spring(self.distance(viewport, now), velocity, now);
        }
    }

    /// See a wheel event before the surface does. Returns true when it only
    /// moves the stretch and the surface must not scroll.
    fn intercept(&mut self, phase: TouchPhase, delta: f32, viewport: f32, now: Instant) -> bool {
        let gap = self
            .last_event
            .replace(now)
            .map_or(Duration::MAX, |last| now.saturating_duration_since(last));
        match phase {
            TouchPhase::Started => self.gesture = Gesture::Touching,
            TouchPhase::Ended => {
                // Fingers that paused before lifting have no speed left.
                let velocity = if gap < Duration::from_millis(100) {
                    self.velocity
                } else {
                    0.0
                };
                self.release(velocity, viewport, now);
                self.gesture = Gesture::Momentum {
                    spent: self.stretch != Stretch::None,
                };
                return false;
            }
            _ if gap > MOMENTUM_GAP && matches!(self.gesture, Gesture::Momentum { .. }) => {
                self.gesture = Gesture::None;
            }
            _ => {}
        }
        // Delivery times jitter, so keep the interval near a display frame.
        self.velocity = delta / gap.as_secs_f32().clamp(0.008, 0.032);
        match self.gesture {
            Gesture::None => false,
            Gesture::Momentum { spent } => spent,
            Gesture::Touching => {
                let travel = match self.stretch {
                    Stretch::None => return false,
                    Stretch::Held { travel } => travel,
                    // Resting fingers leave the spring alone; moving ones
                    // catch the content where it is.
                    Stretch::Spring { .. } if delta == 0.0 => return true,
                    Stretch::Spring { .. } => unresist(self.distance(viewport, now), viewport),
                };
                let next = travel + delta;
                self.stretch = if travel * next > 0.0 {
                    Stretch::Held { travel: next }
                } else {
                    Stretch::None
                };
                true
            }
        }
    }

    /// The surface reached its end with `excess` left over.
    fn overshoot(&mut self, excess: f32, now: Instant) -> bool {
        match self.gesture {
            Gesture::None | Gesture::Momentum { spent: true } => false,
            Gesture::Touching => {
                self.stretch = Stretch::Held { travel: excess };
                true
            }
            Gesture::Momentum { spent: false } => {
                self.spring(0.0, self.velocity, now);
                self.gesture = Gesture::Momentum { spent: true };
                true
            }
        }
    }
}

/// The part of `delta` left over when it moved a surface only from `before` to
/// `after`.
///
/// Compares positions rather than a maximum because a list's reported maximum
/// leaves out its padding. A bottom-aligned list reports that same maximum as
/// its position while pinned to the tail, so with padding the position can jump
/// on the event that leaves or rejoins the tail. Scrolling up therefore only
/// counts at the top, and an event that seems to move the content backwards
/// waits for the next one.
fn excess(delta: f32, before: f32, after: f32) -> Option<f32> {
    let moved = before - after;
    if moved * delta < 0.0 || (delta > 0.0 && after > SETTLED) {
        return None;
    }
    let excess = delta - moved;
    (excess * delta > 0.0 && excess.abs() > 0.01).then_some(excess)
}

/// Give `child`, which must scroll `surface` vertically, a native-feeling
/// bounce at both ends. `state` is the surface's scrollbar state.
///
/// Mouse wheels, content that fits its viewport, and reduce-motion all keep
/// GPUI's hard stop.
pub fn bounce<S: Scrollable + Clone + 'static>(
    surface: &S,
    state: &Rc<ScrollbarState>,
    child: impl IntoElement,
) -> BounceElement<S> {
    BounceElement {
        surface: surface.clone(),
        state: state.clone(),
        child: child.into_any_element(),
    }
}

pub struct BounceElement<S> {
    surface: S,
    state: Rc<ScrollbarState>,
    child: AnyElement,
}

impl<S: Scrollable + Clone + 'static> Element for BounceElement<S> {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let shift = if cx.reduce_motion() {
            *self.state.bounce.borrow_mut() = Bounce::default();
            0.0
        } else {
            let (distance, animating) = self.state.bounce.borrow_mut().frame(
                f32::from(bounds.size.height),
                cx.background_executor().now(),
            );
            if animating {
                window.request_animation_frame();
            }
            // Whole device pixels keep text from shimmering as it settles.
            let scale = window.scale_factor();
            (distance * scale).round() / scale
        };
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.with_element_offset(point(Pixels::ZERO, px(shift)), |window| {
                self.child.prepaint(window, cx);
            });
        });
        hitbox
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !cx.reduce_motion() {
            self.listen(bounds, hitbox.clone(), window);
        }
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            self.child.paint(window, cx);
        });
    }
}

impl<S: Scrollable + Clone + 'static> BounceElement<S> {
    /// Registered before the child paints, so in the bubble phase this hears
    /// about a wheel event last: after the surface scrolled, and only if no
    /// nested scroll area claimed it.
    fn listen(&self, bounds: Bounds<Pixels>, hitbox: Hitbox, window: &mut Window) {
        let view = window.current_view();
        let viewport = f32::from(bounds.size.height);

        let surface = self.surface.clone();
        let state = self.state.clone();
        // Where the surface stood before this event scrolled it.
        let mut before = 0.0;
        window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
            // A wheel that scrolls in lines stops dead, as it does natively.
            if !event.delta.precise() {
                return;
            }
            let delta = event.delta.pixel_delta(window.line_height());
            let (across, delta) = (f32::from(delta.x), f32::from(delta.y));
            let over = hitbox.should_handle_scroll(window);
            let now = cx.background_executor().now();
            let mut bounce = state.bounce.borrow_mut();
            match phase {
                DispatchPhase::Capture => {
                    before = f32::from(surface.settled());
                    // The gesture is tracked wherever the pointer is, so it
                    // is known by the time the pointer arrives here.
                    let stretch = bounce.stretch;
                    let claimed = bounce.intercept(event.touch_phase, delta, viewport, now);
                    if bounce.stretch != stretch {
                        cx.notify(view);
                    }
                    if claimed && over {
                        cx.stop_propagation();
                    }
                }
                DispatchPhase::Bubble => {
                    let after = f32::from(surface.settled());
                    // Padding alone can make a list scroll, which only its
                    // position shows.
                    let scrolls = f32::from(surface.max_offset()).max(before).max(after) > SETTLED;
                    if over
                        && scrolls
                        && delta.abs() > across.abs()
                        && let Some(excess) = excess(delta, before, after)
                        && bounce.overshoot(excess, now)
                    {
                        cx.notify(view);
                    }
                }
            }
        });

        let state = self.state.clone();
        window.on_mouse_event(move |_: &MouseMoveEvent, phase, _, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let mut bounce = state.bounce.borrow_mut();
            let now = cx.background_executor().now();
            if matches!(bounce.stretch, Stretch::Held { .. })
                && bounce
                    .last_event
                    .is_none_or(|last| now.saturating_duration_since(last) > LOST_LIFT)
            {
                bounce.release(0.0, viewport, now);
                cx.notify(view);
            }
        });
    }
}

impl<S: Scrollable + Clone + 'static> IntoElement for BounceElement<S> {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::scrollbar::ScrollbarState;
    use gpui::{
        Context, ListAlignment, ListState, Render, ScrollDelta, ScrollHandle, TestAppContext,
        VisualTestContext, div, list, prelude::*,
    };

    const VIEWPORT: f32 = 200.0;
    const FRAME: Duration = Duration::from_millis(16);

    #[test]
    fn resistance_grows_and_can_be_inverted() {
        assert!(resist(10.0, VIEWPORT) > 0.0);
        assert!(resist(-10.0, VIEWPORT) < 0.0);
        assert!(resist(200.0, VIEWPORT) < 2.0 * resist(100.0, VIEWPORT));
        assert!(resist(1.0e6, VIEWPORT) < VIEWPORT);
        for travel in [-300.0, -5.0, 0.0, 5.0, 300.0] {
            let round_trip = unresist(resist(travel, VIEWPORT), VIEWPORT);
            assert!(
                (round_trip - travel).abs() < 0.1,
                "{travel} -> {round_trip}"
            );
        }
    }

    #[test]
    fn only_the_unused_part_of_a_delta_is_excess() {
        assert_eq!(excess(30.0, 100.0, 70.0), None);
        assert_eq!(excess(30.0, 10.0, 0.0), Some(20.0));
        assert_eq!(excess(-30.0, 90.0, 100.0), Some(-20.0));
        assert_eq!(excess(-30.0, 100.0, 100.0), Some(-30.0));
        assert_eq!(excess(0.0, 0.0, 0.0), None);
        // Leaving and rejoining a padded tail, whose position is reported
        // without the padding.
        assert_eq!(excess(10.0, 100.0, 130.0), None);
        assert_eq!(excess(-30.0, 135.0, 100.0), None);
        // Parked past the end until the next layout.
        assert_eq!(excess(-30.0, 300.0, 100.0), None);
    }

    #[test]
    fn a_spring_settles_without_crossing_the_edge() {
        let start = Instant::now();
        for (from, velocity) in [(40.0, 0.0), (0.0, 3_000.0), (-40.0, 9_000.0), (30.0, 900.0)] {
            let mut bounce = Bounce::default();
            bounce.spring(from, velocity, start);
            let side = if from == 0.0 { velocity } else { from };
            let mut frames = 0;
            loop {
                frames += 1;
                let (distance, animating) = bounce.frame(VIEWPORT, start + FRAME * frames);
                assert!(distance * side >= 0.0, "{from} {velocity}: {distance}");
                assert!(distance.abs() < VIEWPORT);
                if !animating {
                    assert_eq!(distance, 0.0);
                    break;
                }
                assert!(frames < 60, "{from} {velocity} never settled");
            }
            assert!(frames > 5);
        }
    }

    enum Surface {
        Div(ScrollHandle),
        List(ListState),
    }

    struct Harness {
        surface: Surface,
        state: Rc<ScrollbarState>,
        rows: usize,
    }

    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let row = |index: usize| {
                div()
                    .h(px(50.0))
                    .w_full()
                    .when(index == 0, |row| row.debug_selector(|| "first".into()))
            };
            let content = match &self.surface {
                Surface::Div(handle) => bounce(
                    handle,
                    &self.state,
                    div()
                        .id("scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(handle)
                        .children((0..self.rows).map(row)),
                )
                .into_any_element(),
                Surface::List(list_state) => bounce(
                    list_state,
                    &self.state,
                    list(list_state.clone(), move |index, _, _| {
                        row(index).into_any_element()
                    })
                    .size_full()
                    .pb(px(10.0)),
                )
                .into_any_element(),
            };
            div().w(px(100.0)).h(px(VIEWPORT)).child(content)
        }
    }

    fn surfaces(rows: usize) -> [Surface; 2] {
        let list_state = ListState::new(rows, ListAlignment::Top, px(1_000.0));
        [Surface::Div(ScrollHandle::new()), Surface::List(list_state)]
    }

    fn open(
        cx: &mut TestAppContext,
        surface: Surface,
        rows: usize,
    ) -> (gpui::Entity<Harness>, &mut VisualTestContext) {
        let (harness, cx) = cx.add_window_view(|_, _| Harness {
            surface,
            state: ScrollbarState::new(),
            rows,
        });
        cx.run_until_parked();
        (harness, cx)
    }

    fn wheel(cx: &mut VisualTestContext, phase: TouchPhase, delta: f32) {
        cx.executor().advance_clock(FRAME);
        cx.simulate_event(ScrollWheelEvent {
            position: point(px(50.0), px(100.0)),
            delta: ScrollDelta::Pixels(point(px(0.0), px(delta))),
            touch_phase: phase,
            ..Default::default()
        });
    }

    fn next_frame(cx: &mut VisualTestContext) -> usize {
        cx.executor().advance_clock(FRAME);
        let callbacks = cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        callbacks
    }

    fn first_top(cx: &mut VisualTestContext) -> f32 {
        f32::from(cx.debug_bounds("first").expect("first row").top())
    }

    fn scrolled(harness: &gpui::Entity<Harness>, cx: &mut VisualTestContext) -> f32 {
        harness.read_with(cx, |harness, _| match &harness.surface {
            Surface::Div(handle) => f32::from(handle.settled()),
            Surface::List(list_state) => f32::from(list_state.settled()),
        })
    }

    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..60 {
            if next_frame(cx) == 0 {
                return;
            }
        }
        panic!("the spring kept requesting frames");
    }

    #[gpui::test]
    fn pulling_past_the_top_stretches_then_springs_back(cx: &mut TestAppContext) {
        for surface in surfaces(20) {
            let (harness, cx) = open(cx, surface, 20);
            wheel(cx, TouchPhase::Started, 0.0);
            wheel(cx, TouchPhase::Moved, 60.0);
            let first = first_top(cx);
            wheel(cx, TouchPhase::Moved, 60.0);
            let held = first_top(cx);
            assert!(first > 0.0 && held > first, "{first} {held}");
            assert_eq!(scrolled(&harness, cx), 0.0);

            // Resting fingers hold the stretch without redrawing.
            assert_eq!(next_frame(cx), 0);
            assert_eq!(first_top(cx), held);

            wheel(cx, TouchPhase::Ended, 0.0);
            settle(cx);
            assert_eq!(first_top(cx), 0.0);
            assert_eq!(scrolled(&harness, cx), 0.0);
        }
    }

    #[gpui::test]
    fn reversing_unwinds_the_stretch_before_scrolling(cx: &mut TestAppContext) {
        for surface in surfaces(20) {
            let (harness, cx) = open(cx, surface, 20);
            wheel(cx, TouchPhase::Started, 0.0);
            wheel(cx, TouchPhase::Moved, 100.0);
            wheel(cx, TouchPhase::Moved, -60.0);
            assert!(first_top(cx) > 0.0);
            assert_eq!(scrolled(&harness, cx), 0.0);
            wheel(cx, TouchPhase::Moved, -60.0);
            assert_eq!(first_top(cx), 0.0);
            wheel(cx, TouchPhase::Moved, -30.0);
            assert_eq!(scrolled(&harness, cx), 30.0);
        }
    }

    #[gpui::test]
    fn momentum_carries_past_the_bottom_once(cx: &mut TestAppContext) {
        for surface in surfaces(6) {
            // A list keeps its bottom padding in reach before it bounces.
            let end = match &surface {
                Surface::Div(_) => 100.0,
                Surface::List(_) => 110.0,
            };
            let (harness, cx) = open(cx, surface, 6);
            wheel(cx, TouchPhase::Started, 0.0);
            wheel(cx, TouchPhase::Moved, -40.0);
            wheel(cx, TouchPhase::Ended, 0.0);
            wheel(cx, TouchPhase::Moved, -40.0);
            assert_eq!(scrolled(&harness, cx), 80.0);
            wheel(cx, TouchPhase::Moved, -40.0);
            assert_eq!(scrolled(&harness, cx), end);

            let shift = |harness: &gpui::Entity<Harness>, cx: &mut VisualTestContext| {
                let now = cx.executor().now();
                harness.read_with(cx, |harness, _| {
                    harness.state.bounce.borrow().distance(VIEWPORT, now)
                })
            };
            next_frame(cx);
            assert!(shift(&harness, cx) < -1.0);
            // What is left of the momentum neither scrolls nor bounces again.
            for _ in 0..60 {
                wheel(cx, TouchPhase::Moved, -20.0);
                next_frame(cx);
            }
            assert_eq!(shift(&harness, cx), 0.0);
            assert_eq!(scrolled(&harness, cx), end);
        }
    }

    #[gpui::test]
    fn wheels_short_content_and_reduced_motion_stop_dead(cx: &mut TestAppContext) {
        for surface in surfaces(20) {
            // No gesture phases: a mouse with smooth scrolling.
            let (_, cx) = open(cx, surface, 20);
            wheel(cx, TouchPhase::Moved, 60.0);
            assert_eq!(first_top(cx), 0.0);
        }
        for surface in surfaces(2) {
            let (_, cx) = open(cx, surface, 2);
            wheel(cx, TouchPhase::Started, 0.0);
            wheel(cx, TouchPhase::Moved, 60.0);
            assert_eq!(first_top(cx), 0.0);
        }
        cx.update(|cx| cx.set_reduce_motion(true));
        for surface in surfaces(20) {
            let (_, cx) = open(cx, surface, 20);
            wheel(cx, TouchPhase::Started, 0.0);
            wheel(cx, TouchPhase::Moved, 60.0);
            assert_eq!(first_top(cx), 0.0);
        }
    }

    #[gpui::test]
    fn a_pointer_move_releases_a_stretch_whose_lift_was_lost(cx: &mut TestAppContext) {
        for surface in surfaces(20) {
            let (_, cx) = open(cx, surface, 20);
            wheel(cx, TouchPhase::Started, 0.0);
            wheel(cx, TouchPhase::Moved, 100.0);
            assert!(first_top(cx) > 0.0);
            cx.executor().advance_clock(Duration::from_millis(200));
            cx.simulate_mouse_move(point(px(40.0), px(90.0)), None, gpui::Modifiers::none());
            settle(cx);
            assert_eq!(first_top(cx), 0.0);
        }
    }

    /// Stands in for the transcript: rows of changing height, optional blank
    /// space held below them, and a scroll area nested in the last row.
    struct Transcript {
        rows: ListState,
        state: Rc<ScrollbarState>,
        tail_height: Rc<std::cell::Cell<f32>>,
        end_space: f32,
        nested: ScrollHandle,
        built: Rc<std::cell::Cell<usize>>,
    }

    impl Render for Transcript {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let last = self.rows.item_count() - 1;
            let tail_height = self.tail_height.clone();
            let nested = self.nested.clone();
            let built = self.built.clone();
            div().w(px(100.0)).h(px(VIEWPORT)).child(bounce(
                &self.rows,
                &self.state,
                list(self.rows.clone(), move |index, _, _| {
                    built.set(built.get() + 1);
                    if index != last {
                        return div().h(px(50.0)).w_full().into_any_element();
                    }
                    let wheel = nested.clone();
                    div()
                        .debug_selector(|| "tail".into())
                        .h(px(tail_height.get()))
                        .w_full()
                        .child(
                            div()
                                .id("nested")
                                .debug_selector(|| "nested".into())
                                .h(px(40.0))
                                .w_full()
                                .overflow_y_scroll()
                                .track_scroll(&nested)
                                .on_scroll_wheel(move |_, _, cx| {
                                    crate::ui::contain_scroll(&wheel, cx)
                                })
                                .child(div().h(px(100.0)).w_full()),
                        )
                        .into_any_element()
                })
                .size_full()
                .pb(px(self.end_space)),
            ))
        }
    }

    fn open_transcript(
        cx: &mut TestAppContext,
        alignment: ListAlignment,
        end_space: f32,
    ) -> (gpui::Entity<Transcript>, &mut VisualTestContext) {
        let rows = ListState::new(40, alignment, px(100.0));
        rows.set_size_hints(0..40, (0..40).map(|_| Some(px(50.0))));
        let (view, cx) = cx.add_window_view(|_, _| Transcript {
            rows,
            state: ScrollbarState::new(),
            tail_height: Rc::new(std::cell::Cell::new(50.0)),
            end_space,
            nested: ScrollHandle::new(),
            built: Rc::default(),
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.rows.scroll_to_end();
            cx.notify();
        });
        cx.run_until_parked();
        (view, cx)
    }

    fn tail_bottom(cx: &mut VisualTestContext) -> f32 {
        f32::from(cx.debug_bounds("tail").expect("tail row").bottom())
    }

    #[gpui::test]
    fn a_growing_tail_stays_pinned_through_a_bounce(cx: &mut TestAppContext) {
        let (view, cx) = open_transcript(cx, ListAlignment::Bottom, 0.0);
        let pinned = |view: &gpui::Entity<Transcript>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.rows.logical_scroll_top().item_ix == 40)
        };
        assert_eq!(tail_bottom(cx), VIEWPORT);
        wheel(cx, TouchPhase::Started, 0.0);
        wheel(cx, TouchPhase::Moved, -100.0);
        let held = tail_bottom(cx);
        assert!(held < VIEWPORT && pinned(&view, cx));

        // A reply streams in while the fingers hold, then while it returns.
        let grow = |cx: &mut VisualTestContext| {
            view.update(cx, |view, cx| {
                view.tail_height.set(view.tail_height.get() + 35.0);
                view.rows.remeasure_items(39..40);
                cx.notify();
            });
            cx.run_until_parked();
        };
        grow(cx);
        assert_eq!(tail_bottom(cx), held);
        wheel(cx, TouchPhase::Ended, 0.0);
        next_frame(cx);
        grow(cx);
        assert!(tail_bottom(cx) < VIEWPORT);
        settle(cx);
        assert_eq!(tail_bottom(cx), VIEWPORT);
        assert!(pinned(&view, cx));
    }

    /// Side Chat follows through GPUI's tail mode rather than a bottom-aligned
    /// list.
    #[gpui::test]
    fn tail_mode_keeps_following_through_a_bounce(cx: &mut TestAppContext) {
        let (view, cx) = open_transcript(cx, ListAlignment::Top, 0.0);
        let grow = |cx: &mut VisualTestContext| {
            view.update(cx, |view, cx| {
                view.tail_height.set(view.tail_height.get() + 35.0);
                view.rows.remeasure_items(39..40);
                cx.notify();
            });
            cx.run_until_parked();
        };
        view.update(cx, |view, cx| {
            view.rows.set_follow_mode(gpui::FollowMode::Tail);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(tail_bottom(cx), VIEWPORT);

        wheel(cx, TouchPhase::Started, 0.0);
        wheel(cx, TouchPhase::Moved, -100.0);
        let held = tail_bottom(cx);
        assert!(held < VIEWPORT);
        grow(cx);
        assert_eq!(tail_bottom(cx), held);
        wheel(cx, TouchPhase::Ended, 0.0);
        next_frame(cx);
        grow(cx);
        settle(cx);
        assert_eq!(tail_bottom(cx), VIEWPORT);

        // Reading back stops following, without a stretch in between.
        wheel(cx, TouchPhase::Started, 0.0);
        wheel(cx, TouchPhase::Moved, 30.0);
        assert_eq!(tail_bottom(cx), VIEWPORT + 30.0);
        grow(cx);
        assert_eq!(tail_bottom(cx), VIEWPORT + 65.0);
    }

    #[gpui::test]
    fn leaving_the_tail_never_stretches(cx: &mut TestAppContext) {
        for alignment in [ListAlignment::Bottom, ListAlignment::Top] {
            for end_space in [0.0, 60.0] {
                let (view, cx) = open_transcript(cx, alignment, end_space);
                assert_eq!(tail_bottom(cx), VIEWPORT - end_space);
                wheel(cx, TouchPhase::Started, 0.0);
                for step in 1..=3 {
                    wheel(cx, TouchPhase::Moved, 5.0);
                    assert_eq!(tail_bottom(cx), VIEWPORT - end_space + 5.0 * step as f32);
                    view.read_with(cx, |view, _| {
                        assert_eq!(view.state.bounce.borrow().stretch, Stretch::None);
                    });
                }
                // Rejoining it spends the way back before stretching. A padded
                // bottom-aligned list re-pins on the first event past the end,
                // so the stretch may wait for the second.
                wheel(cx, TouchPhase::Moved, -15.0);
                assert_eq!(tail_bottom(cx), VIEWPORT - end_space);
                wheel(cx, TouchPhase::Moved, -40.0);
                wheel(cx, TouchPhase::Moved, -40.0);
                assert!(tail_bottom(cx) < VIEWPORT - end_space);
            }
        }
    }

    #[gpui::test]
    fn a_nested_scroll_area_keeps_its_gesture(cx: &mut TestAppContext) {
        let (view, cx) = open_transcript(cx, ListAlignment::Bottom, 0.0);
        let position = cx.debug_bounds("nested").expect("nested").center();
        let scroll = |cx: &mut VisualTestContext, phase, delta: f32| {
            cx.executor().advance_clock(FRAME);
            cx.simulate_event(ScrollWheelEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.0), px(delta))),
                touch_phase: phase,
                ..Default::default()
            });
        };
        scroll(cx, TouchPhase::Started, 0.0);
        scroll(cx, TouchPhase::Moved, -30.0);
        assert_eq!(tail_bottom(cx), VIEWPORT);
        view.read_with(cx, |view, _| {
            assert_eq!(view.nested.offset().y, px(-30.0));
        });
        // Its own end hands the gesture to the transcript, as before.
        scroll(cx, TouchPhase::Moved, -60.0);
        scroll(cx, TouchPhase::Moved, -60.0);
        assert!(tail_bottom(cx) < VIEWPORT);
    }

    #[gpui::test]
    fn a_bounce_frame_builds_no_more_rows_than_a_scroll_frame(cx: &mut TestAppContext) {
        let (view, cx) = open_transcript(cx, ListAlignment::Bottom, 0.0);
        let built = |view: &gpui::Entity<Transcript>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.built.take())
        };
        wheel(cx, TouchPhase::Started, 0.0);
        built(&view, cx);
        wheel(cx, TouchPhase::Moved, 20.0);
        let scrolling = built(&view, cx);
        wheel(cx, TouchPhase::Moved, -20.0);
        wheel(cx, TouchPhase::Moved, -80.0);
        wheel(cx, TouchPhase::Ended, 0.0);
        built(&view, cx);
        let mut frames = 0;
        while next_frame(cx) > 0 {
            frames += 1;
            assert!(built(&view, cx) <= scrolling);
            assert!(frames < 60);
        }
        // At rest nothing asks for another frame.
        assert_eq!(next_frame(cx), 0);
        assert_eq!(built(&view, cx), 0);
    }
}
