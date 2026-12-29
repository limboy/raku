//! Overlay scrollbar for a virtualized [`ListState`].
//!
//! Drawn as a single quad from geometry the list already tracks, with the drag
//! and click listeners registered during paint. That keeps it to one element
//! and no layout children, so the scrollbar costs the transcript essentially
//! nothing per frame.
//!
//! It follows AppKit's overlay scrollers: hidden at rest, revealed while the
//! content moves, held briefly, then faded out — and revealed again, wider,
//! whenever the pointer is over its track.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, BorderStyle, Bounds, Hsla, IntoElement, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, Styled, Window, canvas, fill,
    linear_color_stop, linear_gradient, point, prelude::*, px, quad, size,
};

use super::bounce::Bounce;
use crate::theme::Theme;

/// Track width, and the thumb's resting and hovered widths inside it.
const TRACK_WIDTH: f32 = 11.0;
const THUMB_WIDTH: f32 = 5.0;
const THUMB_WIDTH_ACTIVE: f32 = 8.0;
const THUMB_MIN_HEIGHT: f32 = 28.0;
const TRACK_INSET: f32 = 2.0;

/// How long the bar stays at full strength after the last scroll, and how long
/// it then takes to fade out. Tuned to feel like AppKit's overlay scrollers.
const HOLD: Duration = Duration::from_millis(900);
const FADE: Duration = Duration::from_millis(350);

/// Logical item position of a virtualized list, used to keep scrollbar thumb
/// size and progression steady while off-screen items change height as they
/// are measured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollAnchor {
    pub item_ix: usize,
    pub offset_in_item: Pixels,
    pub item_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DragState {
    /// Pointer's offset inside the thumb at grab time, in pixels.
    grab_offset: f32,
    /// Locked thumb height for the duration of the drag.
    thumb_height: Pixels,
    /// Current thumb top relative to `track.top()`.
    thumb_top_offset: Pixels,
    /// Thumb top relative to `track.top()` where this drag started.
    anchor_thumb_top: Pixels,
    /// Scroll offset corresponding to `anchor_thumb_top`.
    anchor_scroll_offset: Pixels,
    /// Maximum scroll offset captured for this drag.
    drag_max_offset: Pixels,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct StabilizedScroll {
    track_height: Pixels,
    viewport_height: Pixels,
    item_count: usize,
    anchor_item_ix: usize,
    anchor_offset_in_item: Pixels,
    last_offset: Pixels,
    last_max_offset: Pixels,
    thumb_height: Pixels,
    progress: f32,
    post_drag: bool,
}

/// Cross-frame scrollbar state. The owner holds one per scrollable surface.
#[derive(Debug, Default)]
pub struct ScrollbarState {
    drag: Cell<Option<DragState>>,
    hovered: Cell<bool>,
    /// When the content last moved, which starts the hold-then-fade timer.
    last_scroll: Cell<Option<Instant>>,
    /// Offset at the previous paint, to notice movement.
    last_offset: Cell<Option<Pixels>>,
    /// Logical scroll anchor at the previous paint, to notice movement when
    /// off-screen expansion cancels the pixel delta.
    last_anchor: Cell<Option<ScrollAnchor>>,
    /// Stabilized thumb geometry across the current visible scroll gesture.
    stabilized: Cell<Option<StabilizedScroll>>,
    /// A hold-expiry wake is in flight; see `arm_fade_wake`.
    fade_wake_armed: Cell<bool>,
    /// Elastic overscroll, for surfaces wrapped in [`super::bounce::bounce`].
    pub(super) bounce: RefCell<Bounce>,
}

impl ScrollbarState {
    pub fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    /// Clear scroll tracking state when the underlying surface is replaced
    /// (for example switching sessions), without disturbing hover tracking or
    /// any in-flight fade-wake task.
    pub fn reset(&self) {
        self.drag.set(None);
        self.last_scroll.set(None);
        self.last_offset.set(None);
        self.last_anchor.set(None);
        self.stabilized.set(None);
        self.bounce.take();
    }

    /// True while the thumb is held. The bar writes offsets straight into the
    /// surface without going through its scroll handler, so a surface that
    /// tracks its own scroll intent has no other way to hear about a drag.
    pub fn is_grabbed(&self) -> bool {
        self.drag.get().is_some()
    }

    /// True while the pointer is over the track or a drag is in progress.
    /// Bubble-phase mouse listeners run in reverse registration order, so a
    /// surface painted beneath the bar hears these events too and must be able
    /// to ignore the ones the bar is handling.
    pub fn engaged(&self) -> bool {
        self.hovered.get() || self.is_grabbed()
    }

    /// Note the current scroll offset, starting the reveal timer when it moved.
    /// The first observation only seeds the baseline, so a transcript that opens
    /// already scrolled to its tail does not flash its scrollbar.
    fn observe(&self, offset: Pixels, anchor: Option<ScrollAnchor>, now: Instant) {
        let prev_offset = self.last_offset.replace(Some(offset));
        let prev_anchor = self.last_anchor.replace(anchor);
        let Some(previous) = prev_offset else {
            return;
        };
        let offset_moved = (offset - previous).abs() > px(0.5);
        let anchor_moved = match (prev_anchor, anchor) {
            (Some(prev), Some(curr)) if prev.item_count == curr.item_count => {
                curr.item_ix != prev.item_ix
                    || (curr.offset_in_item - prev.offset_in_item).abs() > px(0.5)
            }
            _ => false,
        };
        if offset_moved || anchor_moved {
            self.last_scroll.set(Some(now));
        }
    }
}

/// Overlay opacity: solid while hovered or dragging, otherwise held briefly
/// after a scroll and then faded out (or hidden immediately under reduce-motion).
fn opacity(
    since_scroll: Option<Duration>,
    hovered: bool,
    grabbed: bool,
    reduce_motion: bool,
) -> f32 {
    if hovered || grabbed {
        return 1.0;
    }
    let Some(elapsed) = since_scroll else {
        return 0.0;
    };
    if elapsed < HOLD {
        return 1.0;
    }
    if reduce_motion {
        return 0.0;
    }
    let fading = (elapsed - HOLD).as_secs_f32() / FADE.as_secs_f32();
    (1.0 - fading).clamp(0.0, 1.0)
}

/// Resolved scrollbar geometry, or `None` when the surface does not scroll.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    /// Thumb rect within the track.
    thumb: Bounds<Pixels>,
    /// Travel available to the thumb along the track.
    travel: Pixels,
    /// Scrollable content beyond the viewport.
    max_offset: Pixels,
}

/// Build a thumb rect and travel range from resolved thumb height and progress.
fn build_geometry(
    track: Bounds<Pixels>,
    thumb_width: Pixels,
    thumb_height: Pixels,
    progress: f32,
    max_offset: Pixels,
) -> Geometry {
    let track_height = track.size.height;
    let thumb_height = thumb_height.clamp(px(THUMB_MIN_HEIGHT).min(track_height), track_height);
    let travel = (track_height - thumb_height).max(Pixels::ZERO);
    let progress = progress.clamp(0.0, 1.0);
    Geometry {
        thumb: Bounds::new(
            point(
                track.right() - thumb_width - px(TRACK_INSET),
                track.top() + travel * progress,
            ),
            size(thumb_width, thumb_height),
        ),
        travel,
        max_offset,
    }
}

/// Compute the thumb rect for a track. Pure, so the mapping between scroll
/// offset and thumb position is unit-testable.
fn geometry(
    track: Bounds<Pixels>,
    viewport_height: Pixels,
    max_offset: Pixels,
    offset: Pixels,
    thumb_width: Pixels,
) -> Option<Geometry> {
    if viewport_height <= Pixels::ZERO || max_offset <= px(0.5) || track.size.height <= Pixels::ZERO
    {
        return None;
    }
    let content_height = viewport_height + max_offset;
    let track_height = track.size.height;
    let thumb_height = track_height * (viewport_height / content_height);
    let progress = (offset / max_offset).clamp(0.0, 1.0);
    Some(build_geometry(
        track,
        thumb_width,
        thumb_height,
        progress,
        max_offset,
    ))
}

fn compare_scroll_anchor(
    curr: ScrollAnchor,
    prev_item_ix: usize,
    prev_offset_in_item: Pixels,
) -> Ordering {
    curr.item_ix.cmp(&prev_item_ix).then_with(|| {
        let delta = curr.offset_in_item - prev_offset_in_item;
        if delta < px(-0.01) {
            Ordering::Less
        } else if delta > px(0.01) {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    })
}

/// Keep thumb length steady and thumb progression monotonic across a visible
/// scroll gesture on a virtualized list whose unmeasured items may change height
/// as they scroll into overdraw.
#[allow(clippy::too_many_arguments)]
fn stabilize_list_geometry(
    prev: Option<StabilizedScroll>,
    track: Bounds<Pixels>,
    viewport_height: Pixels,
    max_offset: Pixels,
    raw_offset: Pixels,
    anchor: ScrollAnchor,
    thumb_width: Pixels,
    visible: bool,
) -> Option<(Geometry, StabilizedScroll)> {
    if viewport_height <= Pixels::ZERO || max_offset <= px(0.5) || track.size.height <= Pixels::ZERO
    {
        return None;
    }
    let offset = raw_offset.clamp(Pixels::ZERO, max_offset);
    let r_curr = (max_offset - offset).max(Pixels::ZERO);
    let content_height = viewport_height + max_offset;
    let track_height = track.size.height;
    let raw_thumb_height = (track_height * (viewport_height / content_height))
        .max(px(THUMB_MIN_HEIGHT))
        .min(track_height);
    let raw_progress = (offset / max_offset).clamp(0.0, 1.0);

    let (thumb_height, progress, post_drag) = match prev {
        Some(prev)
            if visible
                && prev.item_count == anchor.item_count
                && (prev.track_height - track_height).abs() <= px(0.5)
                && (prev.viewport_height - viewport_height).abs() <= px(0.5) =>
        {
            let r_prev = (prev.last_max_offset - prev.last_offset).max(Pixels::ZERO);
            if r_prev <= px(0.5) && r_curr <= px(0.5) {
                (raw_thumb_height, 1.0, false)
            } else {
                match compare_scroll_anchor(anchor, prev.anchor_item_ix, prev.anchor_offset_in_item)
                {
                    Ordering::Less => {
                        let progress = if offset <= px(0.5) {
                            0.0
                        } else {
                            let step_r = r_curr - r_prev;
                            let step = if step_r > Pixels::ZERO {
                                step_r
                            } else {
                                (prev.last_offset - offset).max(Pixels::ZERO)
                            };
                            if step > Pixels::ZERO {
                                prev.progress
                                    * (f32::from(offset) / (f32::from(offset) + f32::from(step)))
                            } else {
                                prev.progress.min(raw_progress)
                            }
                        };
                        (prev.thumb_height, progress, false)
                    }
                    Ordering::Greater => {
                        let progress = if r_curr <= px(0.5) {
                            1.0
                        } else {
                            let step_y = offset - prev.last_offset;
                            let step = if step_y > Pixels::ZERO {
                                step_y
                            } else {
                                (r_prev - r_curr).max(Pixels::ZERO)
                            };
                            if step > Pixels::ZERO {
                                1.0 - (1.0 - prev.progress)
                                    * (f32::from(r_curr) / (f32::from(r_curr) + f32::from(step)))
                            } else {
                                prev.progress.max(raw_progress)
                            }
                        };
                        (prev.thumb_height, progress, false)
                    }
                    Ordering::Equal => {
                        if prev.post_drag {
                            (prev.thumb_height, prev.progress, false)
                        } else if (max_offset - prev.last_max_offset).abs() > px(0.5) {
                            (raw_thumb_height, raw_progress, false)
                        } else {
                            (prev.thumb_height, prev.progress, false)
                        }
                    }
                }
            }
        }
        _ => (raw_thumb_height, raw_progress, false),
    };

    let progress = progress.clamp(0.0, 1.0);
    let geometry = build_geometry(track, thumb_width, thumb_height, progress, max_offset);
    let next = StabilizedScroll {
        track_height,
        viewport_height,
        item_count: anchor.item_count,
        anchor_item_ix: anchor.item_ix,
        anchor_offset_in_item: anchor.offset_in_item,
        last_offset: offset,
        last_max_offset: max_offset,
        thumb_height: geometry.thumb.size.height,
        progress,
        post_drag,
    };
    Some((geometry, next))
}

/// How far down the content a thumb top of `thumb_top` corresponds to.
fn offset_for_thumb_top(track_top: Pixels, thumb_top: Pixels, geometry: &Geometry) -> Pixels {
    if geometry.travel <= Pixels::ZERO {
        return Pixels::ZERO;
    }
    let progress = ((thumb_top - track_top) / geometry.travel).clamp(0.0, 1.0);
    geometry.max_offset * progress
}

/// Piecewise-linear thumb-to-scroll mapping anchored at the grab point so
/// dragging a stabilized thumb begins with zero jump and reaches exact ends.
fn drag_offset_for_thumb_top(thumb_top_offset: Pixels, travel: Pixels, drag: &DragState) -> Pixels {
    let clamped_top = thumb_top_offset.clamp(Pixels::ZERO, travel.max(Pixels::ZERO));
    if clamped_top <= drag.anchor_thumb_top {
        if drag.anchor_thumb_top <= Pixels::ZERO {
            Pixels::ZERO
        } else {
            let ratio = (clamped_top / drag.anchor_thumb_top).clamp(0.0, 1.0);
            drag.anchor_scroll_offset * ratio
        }
    } else {
        let lower_travel = travel - drag.anchor_thumb_top;
        if lower_travel <= Pixels::ZERO {
            drag.drag_max_offset
        } else {
            let ratio = ((clamped_top - drag.anchor_thumb_top) / lower_travel).clamp(0.0, 1.0);
            drag.anchor_scroll_offset + (drag.drag_max_offset - drag.anchor_scroll_offset) * ratio
        }
    }
}

/// The two things a scrollable surface has to expose. GPUI stores both kinds of
/// offset as a non-positive y; implementations report a downward distance so the
/// geometry above reads the obvious way.
pub trait Scrollable {
    /// Bounds of the visible viewport in window coordinates.
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        Bounds::default()
    }
    /// Height of the visible area.
    fn viewport_height(&self) -> Pixels;
    /// Content height beyond the viewport.
    fn max_offset(&self) -> Pixels;
    /// How far the content is currently scrolled down.
    fn scrolled(&self) -> Pixels;
    /// Where the content rests once GPUI clamps it. A surface whose offset can
    /// sit past an end until the next layout must override this.
    fn settled(&self) -> Pixels {
        self.scrolled()
    }
    fn scroll_to(&self, offset: Pixels);
    fn drag_started(&self) {}
    fn drag_ended(&self) {}
    fn scroll_anchor(&self) -> Option<ScrollAnchor> {
        None
    }
}

impl Scrollable for ListState {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        ListState::viewport_bounds(self)
    }

    fn viewport_height(&self) -> Pixels {
        self.viewport_bounds().size.height
    }

    fn max_offset(&self) -> Pixels {
        self.max_offset_for_scrollbar().y
    }

    fn scrolled(&self) -> Pixels {
        -self.scroll_px_offset_for_scrollbar().y
    }

    fn scroll_to(&self, offset: Pixels) {
        self.set_offset_from_scrollbar(point(Pixels::ZERO, -offset));
    }

    fn drag_started(&self) {
        self.scrollbar_drag_started();
    }

    fn drag_ended(&self) {
        self.scrollbar_drag_ended();
    }

    fn scroll_anchor(&self) -> Option<ScrollAnchor> {
        let top = self.logical_scroll_top();
        Some(ScrollAnchor {
            item_ix: top.item_ix,
            offset_in_item: top.offset_in_item,
            item_count: self.item_count(),
        })
    }
}

impl Scrollable for ScrollHandle {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.bounds()
    }

    fn viewport_height(&self) -> Pixels {
        self.bounds().size.height
    }

    fn max_offset(&self) -> Pixels {
        self.max_offset().y
    }

    fn scrolled(&self) -> Pixels {
        -self.offset().y
    }

    fn settled(&self) -> Pixels {
        self.scrolled()
            .clamp(Pixels::ZERO, Scrollable::max_offset(self))
    }

    fn scroll_to(&self, offset: Pixels) {
        let x = self.offset().x;
        self.set_offset(Point::new(x, -offset));
    }
}

fn scroll_to(surface: &impl Scrollable, offset: Pixels, max_offset: Pixels) {
    surface.scroll_to(offset.clamp(Pixels::ZERO, max_offset));
}

/// One in-flight wake for the end of the reveal hold. If the content keeps
/// moving, the paint that this wake triggers finds the hold extended and arms
/// the next wake — one timer alive at a time, one no-op frame per expiry.
fn arm_fade_wake(state: &Rc<ScrollbarState>, view: gpui::EntityId, delay: Duration, cx: &mut App) {
    if state.fade_wake_armed.replace(true) {
        return;
    }
    let state = state.clone();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(delay + Duration::from_millis(16))
            .await;
        state.fade_wake_armed.set(false);
        cx.update(|cx| cx.notify(view));
    })
    .detach();
}

#[derive(Clone, Copy)]
pub enum FadeEdge {
    Top,
    Bottom,
}

/// A paint-only cue at an edge with content outside the viewport. Place after
/// the scrollable child so its freshly laid-out bounds decide visibility.
pub fn edge_fade<S>(scroll: S, side: FadeEdge, surface: Hsla) -> impl IntoElement
where
    S: Scrollable + 'static,
{
    canvas(
        move |bounds, _, _| {
            let scrolled = scroll.scrolled();
            let max_offset = Scrollable::max_offset(&scroll);
            let visible = match side {
                FadeEdge::Top => scrolled > px(0.5),
                FadeEdge::Bottom => max_offset - scrolled > px(0.5),
            };
            visible.then(|| {
                let transparent = surface.opacity(0.0);
                let background = match side {
                    FadeEdge::Top => linear_gradient(
                        180.0,
                        linear_color_stop(surface, 0.0),
                        linear_color_stop(transparent, 1.0),
                    ),
                    FadeEdge::Bottom => linear_gradient(
                        180.0,
                        linear_color_stop(transparent, 0.0),
                        linear_color_stop(surface, 1.0),
                    ),
                };
                fill(bounds, background)
            })
        },
        |_, fade, window, _| {
            if let Some(fade) = fade {
                window.paint_quad(fade);
            }
        },
    )
    .absolute()
    .left_0()
    .w_full()
    .h(px(18.0))
    .when(matches!(side, FadeEdge::Top), |element| element.top_0())
    .when(matches!(side, FadeEdge::Bottom), |element| {
        element.bottom_0()
    })
}

/// An overlay vertical scrollbar pinned to the right edge of its parent.
///
/// The parent must be `relative()`; this element positions itself absolutely
/// and never participates in layout, so adding it cannot change content size.
pub fn vertical<S>(surface: &S, state: &Rc<ScrollbarState>) -> impl IntoElement + Styled + use<S>
where
    S: Scrollable + Clone + 'static,
{
    let list = surface.clone();
    let state = state.clone();
    canvas(
        |_, _, _| (),
        move |track: Bounds<Pixels>, _, window: &mut Window, cx: &mut App| {
            let theme = Theme::current(cx);
            let viewport_height = list.viewport_height();
            let max_offset = Scrollable::max_offset(&list);
            if viewport_height <= Pixels::ZERO
                || max_offset <= px(0.5)
                || track.size.height <= Pixels::ZERO
            {
                // Not scrollable: release any active drag so GPUI never retains a
                // stale drag height, and paint nothing.
                if state.drag.take().is_some() {
                    list.drag_ended();
                }
                state.stabilized.set(None);
                state.hovered.set(false);
                return;
            }

            let offset = list.scrolled().clamp(Pixels::ZERO, max_offset);
            let anchor = list.scroll_anchor();
            let now = Instant::now();
            state.observe(offset, anchor, now);

            let hovered = state.hovered.get();
            let grabbed = state.is_grabbed();
            let active = hovered || grabbed;
            let thumb_width = px(if active {
                THUMB_WIDTH_ACTIVE
            } else {
                THUMB_WIDTH
            });

            let since_scroll = state
                .last_scroll
                .get()
                .map(|last| now.saturating_duration_since(last));
            let reduce_motion = cx.reduce_motion();
            let opacity = opacity(since_scroll, hovered, grabbed, reduce_motion);

            let resolved = if let Some(drag) = state.drag.get() {
                let thumb_height = drag.thumb_height.min(track.size.height);
                let travel = (track.size.height - thumb_height).max(Pixels::ZERO);
                let progress = if travel > Pixels::ZERO {
                    (drag.thumb_top_offset / travel).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                Some(build_geometry(
                    track,
                    thumb_width,
                    thumb_height,
                    progress,
                    drag.drag_max_offset,
                ))
            } else if let Some(anchor) = anchor {
                stabilize_list_geometry(
                    state.stabilized.get(),
                    track,
                    viewport_height,
                    max_offset,
                    offset,
                    anchor,
                    thumb_width,
                    opacity > 0.0,
                )
                .map(|(geometry, next)| {
                    state.stabilized.set(Some(next));
                    geometry
                })
            } else {
                geometry(track, viewport_height, max_offset, offset, thumb_width)
            };

            let Some(geometry) = resolved else {
                if state.drag.take().is_some() {
                    list.drag_ended();
                }
                state.stabilized.set(None);
                state.hovered.set(false);
                return;
            };

            if opacity > 0.0 {
                window.paint_quad(quad(
                    geometry.thumb,
                    thumb_width / 2.0,
                    if active {
                        theme.text_tertiary
                    } else {
                        theme.text_ghost.opacity(0.55)
                    }
                    .opacity(opacity),
                    px(0.0),
                    gpui::transparent_black(),
                    BorderStyle::default(),
                ));
                if !active {
                    match since_scroll {
                        // The hold is constant-opacity: it needs no repaints,
                        // only a wake at the moment the fade should begin. A
                        // streaming transcript moves its content every commit
                        // and so holds its bar for the whole turn — driving
                        // frames through that hold pinned the pane at pulse
                        // rate for nothing.
                        Some(elapsed) if elapsed < HOLD => {
                            arm_fade_wake(&state, window.current_view(), HOLD - elapsed, cx);
                        }
                        // The fade itself animates; ride the shared pulse
                        // clock, which parks shortly after the bar hides.
                        _ if !reduce_motion => {
                            super::motion::pulse_lease(window.current_view(), cx)
                        }
                        _ => {}
                    }
                }
            }

            let view = window.current_view();

            // Hover is tracked from move events rather than by an interactive
            // child: the bar has to be able to reveal itself while invisible,
            // and a hidden child could not be hovered.
            window.on_mouse_event({
                let state = state.clone();
                move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != gpui::DispatchPhase::Bubble {
                        return;
                    }
                    let hovering = track.contains(&event.position);
                    if state.hovered.replace(hovering) != hovering {
                        cx.notify(view);
                    }
                }
            });

            window.on_mouse_event({
                let list = list.clone();
                let state = state.clone();
                move |event: &MouseDownEvent, phase, _, cx| {
                    if phase != gpui::DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !track.contains(&event.position)
                    {
                        return;
                    }
                    list.drag_started();
                    if geometry.thumb.contains(&event.position) {
                        let thumb_top_offset = geometry.thumb.top() - track.top();
                        state.drag.set(Some(DragState {
                            grab_offset: f32::from(event.position.y - geometry.thumb.top()),
                            thumb_height: geometry.thumb.size.height,
                            thumb_top_offset,
                            anchor_thumb_top: thumb_top_offset,
                            anchor_scroll_offset: offset,
                            drag_max_offset: max_offset,
                        }));
                    } else {
                        // A click on bare track centres the thumb there and
                        // begins dragging from its middle.
                        let half = geometry.thumb.size.height / 2.0;
                        let target_thumb_top = (event.position.y - half - track.top())
                            .clamp(Pixels::ZERO, geometry.travel);
                        let target_offset = offset_for_thumb_top(
                            track.top(),
                            track.top() + target_thumb_top,
                            &geometry,
                        );
                        scroll_to(&list, target_offset, max_offset);
                        state.drag.set(Some(DragState {
                            grab_offset: f32::from(half),
                            thumb_height: geometry.thumb.size.height,
                            thumb_top_offset: target_thumb_top,
                            anchor_thumb_top: target_thumb_top,
                            anchor_scroll_offset: target_offset,
                            drag_max_offset: max_offset,
                        }));
                    }
                    cx.notify(view);
                }
            });

            window.on_mouse_event({
                let list = list.clone();
                let state = state.clone();
                move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != gpui::DispatchPhase::Bubble {
                        return;
                    }
                    let Some(mut drag) = state.drag.get() else {
                        return;
                    };
                    let thumb_height = drag.thumb_height.min(track.size.height);
                    let travel = (track.size.height - thumb_height).max(Pixels::ZERO);
                    let next_thumb_top = (event.position.y - px(drag.grab_offset) - track.top())
                        .clamp(Pixels::ZERO, travel);
                    let target_offset = drag_offset_for_thumb_top(next_thumb_top, travel, &drag);
                    drag.thumb_top_offset = next_thumb_top;
                    state.drag.set(Some(drag));
                    scroll_to(&list, target_offset, drag.drag_max_offset);
                    cx.notify(view);
                }
            });

            window.on_mouse_event({
                let list = list.clone();
                let state = state.clone();
                move |_: &MouseUpEvent, phase, _, cx| {
                    if phase != gpui::DispatchPhase::Bubble {
                        return;
                    }
                    let Some(drag) = state.drag.take() else {
                        return;
                    };
                    list.drag_ended();
                    state.last_scroll.set(Some(Instant::now()));
                    if let Some(post_anchor) = list.scroll_anchor() {
                        let post_max = Scrollable::max_offset(&list);
                        let post_offset = list.scrolled().clamp(Pixels::ZERO, post_max);
                        let thumb_height = drag.thumb_height.min(track.size.height);
                        let travel = (track.size.height - thumb_height).max(Pixels::ZERO);
                        let progress = if travel > Pixels::ZERO {
                            (drag.thumb_top_offset / travel).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        state.stabilized.set(Some(StabilizedScroll {
                            track_height: track.size.height,
                            viewport_height,
                            item_count: post_anchor.item_count,
                            anchor_item_ix: post_anchor.item_ix,
                            anchor_offset_in_item: post_anchor.offset_in_item,
                            last_offset: post_offset,
                            last_max_offset: post_max,
                            thumb_height,
                            progress,
                            post_drag: true,
                        }));
                    }
                    cx.notify(view);
                }
            });
        },
    )
    .absolute()
    .top_0()
    .right_0()
    .h_full()
    .w(px(TRACK_WIDTH))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Bounds<Pixels> {
        Bounds::new(point(px(500.0), px(100.0)), size(px(11.0), px(400.0)))
    }

    #[test]
    fn the_bar_rests_hidden_and_reveals_on_scroll() {
        // Nothing has scrolled yet, so there is nothing to show.
        assert_eq!(opacity(None, false, false, false), 0.0);

        // A scroll reveals it at full strength, and it holds there.
        assert_eq!(opacity(Some(Duration::ZERO), false, false, false), 1.0);
        assert_eq!(
            opacity(Some(HOLD - Duration::from_millis(1)), false, false, false),
            1.0
        );

        // Then it fades out over FADE and stays gone.
        let midway = opacity(Some(HOLD + FADE / 2), false, false, false);
        assert!(
            (0.4..0.6).contains(&midway),
            "expected a half fade, got {midway}"
        );
        assert_eq!(opacity(Some(HOLD + FADE), false, false, false), 0.0);
        assert_eq!(opacity(Some(HOLD + FADE * 10), false, false, false), 0.0);

        // Reduce-motion keeps the hold, then hides in one step with no fade.
        assert_eq!(
            opacity(Some(HOLD - Duration::from_millis(1)), false, false, true),
            1.0
        );
        assert_eq!(opacity(Some(HOLD), false, false, true), 0.0);
    }

    #[test]
    fn hovering_or_dragging_pins_the_bar_visible() {
        // Long past the fade, but the pointer is on the track.
        assert_eq!(opacity(Some(HOLD + FADE * 10), true, false, false), 1.0);
        // Mid-drag the pointer may leave the track entirely.
        assert_eq!(opacity(Some(HOLD + FADE * 10), false, true, false), 1.0);
        // A drag that began before anything scrolled still shows.
        assert_eq!(opacity(None, false, true, false), 1.0);
    }

    #[test]
    fn the_first_observed_offset_only_seeds_the_baseline() {
        let state = ScrollbarState::default();
        let start = Instant::now();

        // Opening a transcript already scrolled to its tail must not flash.
        state.observe(px(4_000.0), None, start);
        assert_eq!(state.last_scroll.get(), None);

        // A real movement starts the timer.
        state.observe(px(3_900.0), None, start);
        assert!(state.last_scroll.get().is_some());

        // Sub-pixel jitter from remeasurement does not count as movement.
        state.last_scroll.set(None);
        state.observe(px(3_900.2), None, start);
        assert_eq!(state.last_scroll.get(), None);
    }

    #[test]
    fn a_surface_that_does_not_scroll_has_no_thumb() {
        assert!(geometry(track(), px(400.0), Pixels::ZERO, Pixels::ZERO, px(5.0)).is_none());
        assert!(geometry(track(), Pixels::ZERO, px(900.0), Pixels::ZERO, px(5.0)).is_none());
    }

    #[test]
    fn thumb_height_tracks_the_visible_fraction() {
        // Viewport is a quarter of the content, so the thumb is a quarter of
        // the track.
        let geometry = geometry(track(), px(400.0), px(1200.0), Pixels::ZERO, px(5.0)).unwrap();
        assert_eq!(geometry.thumb.size.height, px(100.0));
        assert_eq!(geometry.thumb.top(), px(100.0));
        assert_eq!(geometry.travel, px(300.0));
    }

    #[test]
    fn a_tiny_visible_fraction_still_leaves_a_grabbable_thumb() {
        let geometry = geometry(track(), px(400.0), px(100_000.0), Pixels::ZERO, px(5.0)).unwrap();
        assert_eq!(geometry.thumb.size.height, px(THUMB_MIN_HEIGHT));
    }

    #[test]
    fn thumb_position_and_offset_are_inverse() {
        let track = track();
        let geometry = geometry(track, px(400.0), px(1200.0), px(600.0), px(5.0)).unwrap();
        // Halfway down the content puts the thumb halfway along its travel.
        assert_eq!(geometry.thumb.top(), track.top() + px(150.0));
        assert_eq!(
            offset_for_thumb_top(track.top(), geometry.thumb.top(), &geometry),
            px(600.0)
        );
    }

    #[test]
    fn offsets_clamp_at_both_ends() {
        let track = track();
        let geometry = geometry(track, px(400.0), px(1200.0), px(1200.0), px(5.0)).unwrap();
        assert_eq!(
            geometry.thumb.top(),
            track.bottom() - geometry.thumb.size.height
        );

        assert_eq!(
            offset_for_thumb_top(track.top(), track.top() - px(9_999.0), &geometry),
            Pixels::ZERO
        );
        assert_eq!(
            offset_for_thumb_top(track.top(), track.bottom() + px(9_999.0), &geometry),
            px(1200.0)
        );
    }

    #[test]
    fn overscrolled_offsets_do_not_push_the_thumb_past_the_track() {
        let track = track();
        // A momentum overscroll can report more than max for a frame.
        let geometry = geometry(track, px(400.0), px(1200.0), px(5000.0), px(5.0)).unwrap();
        assert!(geometry.thumb.bottom() <= track.bottom() + px(0.001));
    }

    #[test]
    fn upward_scroll_stays_consistent_and_monotonic_as_above_rows_expand() {
        let track = track();
        let viewport = px(400.0);
        let thumb_width = px(5.0);
        let mut max_offset = px(1000.0);
        let mut offset = max_offset;
        let mut anchor = ScrollAnchor {
            item_ix: 50,
            offset_in_item: Pixels::ZERO,
            item_count: 50,
        };

        let (initial_geo, mut state) = stabilize_list_geometry(
            None,
            track,
            viewport,
            max_offset,
            offset,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        let initial_height = initial_geo.thumb.size.height;
        let mut prev_top = initial_geo.thumb.top();

        // Scroll up while newly measured rows above expand by more than the scroll delta.
        for _ in 0..5 {
            let delta = px(120.0);
            let above_growth = px(300.0);
            max_offset += above_growth;
            offset = offset - delta + above_growth;
            anchor.item_ix -= 3;

            let (geo, next) = stabilize_list_geometry(
                Some(state),
                track,
                viewport,
                max_offset,
                offset,
                anchor,
                thumb_width,
                true,
            )
            .unwrap();
            assert_eq!(geo.thumb.size.height, initial_height);
            assert!(
                geo.thumb.top() < prev_top,
                "expected upward thumb movement: {} < {}",
                f32::from(geo.thumb.top()),
                f32::from(prev_top)
            );
            prev_top = geo.thumb.top();
            state = next;
        }

        // Reaching offset zero lands cleanly at the top of the track.
        anchor.item_ix = 0;
        let (top_geo, _) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            max_offset,
            Pixels::ZERO,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(top_geo.thumb.size.height, initial_height);
        assert_eq!(top_geo.thumb.top(), track.top());
    }

    #[test]
    fn upward_scroll_smooths_overestimated_rows_that_shrink() {
        let track = track();
        let viewport = px(400.0);
        let thumb_width = px(5.0);
        let mut max_offset = px(4000.0);
        let mut offset = max_offset;
        let mut anchor = ScrollAnchor {
            item_ix: 50,
            offset_in_item: Pixels::ZERO,
            item_count: 50,
        };

        let (initial_geo, mut state) = stabilize_list_geometry(
            None,
            track,
            viewport,
            max_offset,
            offset,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        let initial_height = initial_geo.thumb.size.height;
        let mut prev_top = initial_geo.thumb.top();

        for _ in 0..5 {
            let delta = px(100.0);
            let shrink = px(250.0);
            max_offset -= shrink;
            offset = (offset - delta - shrink).max(Pixels::ZERO);
            anchor.item_ix -= 4;

            let (geo, next) = stabilize_list_geometry(
                Some(state),
                track,
                viewport,
                max_offset,
                offset,
                anchor,
                thumb_width,
                true,
            )
            .unwrap();
            assert_eq!(geo.thumb.size.height, initial_height);
            assert!(geo.thumb.top() < prev_top);
            prev_top = geo.thumb.top();
            state = next;
        }

        anchor.item_ix = 0;
        let (top_geo, _) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            max_offset,
            Pixels::ZERO,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(top_geo.thumb.size.height, initial_height);
        assert_eq!(top_geo.thumb.top(), track.top());
    }

    #[test]
    fn downward_scroll_stays_consistent_and_lands_at_bottom() {
        let track = track();
        let viewport = px(400.0);
        let thumb_width = px(5.0);
        let mut max_offset = px(1000.0);
        let mut offset = Pixels::ZERO;
        let mut anchor = ScrollAnchor {
            item_ix: 0,
            offset_in_item: Pixels::ZERO,
            item_count: 50,
        };

        let (initial_geo, mut state) = stabilize_list_geometry(
            None,
            track,
            viewport,
            max_offset,
            offset,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        let initial_height = initial_geo.thumb.size.height;
        let mut prev_top = initial_geo.thumb.top();

        for _ in 0..5 {
            let delta = px(150.0);
            let below_growth = px(400.0);
            max_offset += below_growth;
            offset += delta;
            anchor.item_ix += 3;

            let (geo, next) = stabilize_list_geometry(
                Some(state),
                track,
                viewport,
                max_offset,
                offset,
                anchor,
                thumb_width,
                true,
            )
            .unwrap();
            assert_eq!(geo.thumb.size.height, initial_height);
            assert!(geo.thumb.top() > prev_top);
            prev_top = geo.thumb.top();
            state = next;
        }

        anchor.item_ix = 50;
        let (bottom_geo, _) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            max_offset,
            max_offset,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(bottom_geo.thumb.size.height, initial_height);
        assert!((bottom_geo.thumb.bottom() - track.bottom()).abs() <= px(0.001));
    }

    #[test]
    fn reversing_scroll_direction_has_no_jump_and_hits_both_ends() {
        let track = track();
        let viewport = px(400.0);
        let thumb_width = px(5.0);
        let mut max_offset = px(2000.0);
        let mut offset = max_offset;
        let mut anchor = ScrollAnchor {
            item_ix: 40,
            offset_in_item: Pixels::ZERO,
            item_count: 40,
        };

        let (initial_geo, mut state) = stabilize_list_geometry(
            None,
            track,
            viewport,
            max_offset,
            offset,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        let initial_height = initial_geo.thumb.size.height;
        let mut prev_top = initial_geo.thumb.top();

        // Scroll up 3 steps with expansion above.
        for _ in 0..3 {
            let delta = px(200.0);
            let growth = px(350.0);
            max_offset += growth;
            offset = offset - delta + growth;
            anchor.item_ix -= 4;

            let (geo, next) = stabilize_list_geometry(
                Some(state),
                track,
                viewport,
                max_offset,
                offset,
                anchor,
                thumb_width,
                true,
            )
            .unwrap();
            assert_eq!(geo.thumb.size.height, initial_height);
            assert!(geo.thumb.top() < prev_top);
            prev_top = geo.thumb.top();
            state = next;
        }

        // Reverse direction: scroll back down to the bottom.
        for _ in 0..2 {
            let delta = px(200.0);
            offset += delta;
            anchor.item_ix += 4;

            let (geo, next) = stabilize_list_geometry(
                Some(state),
                track,
                viewport,
                max_offset,
                offset,
                anchor,
                thumb_width,
                true,
            )
            .unwrap();
            assert_eq!(geo.thumb.size.height, initial_height);
            assert!(geo.thumb.top() > prev_top);
            prev_top = geo.thumb.top();
            state = next;
        }

        anchor.item_ix = 40;
        let (bottom_geo, next) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            max_offset,
            max_offset,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(bottom_geo.thumb.size.height, initial_height);
        assert!((bottom_geo.thumb.bottom() - track.bottom()).abs() <= px(0.001));
        state = next;

        // Now scroll all the way back to the top.
        anchor.item_ix = 20;
        let (mid_geo, next) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            max_offset,
            max_offset * 0.5,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(mid_geo.thumb.size.height, initial_height);
        assert!(mid_geo.thumb.top() < bottom_geo.thumb.top());

        anchor.item_ix = 0;
        let (top_geo, _) = stabilize_list_geometry(
            Some(next),
            track,
            viewport,
            max_offset,
            Pixels::ZERO,
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(top_geo.thumb.size.height, initial_height);
        assert_eq!(top_geo.thumb.top(), track.top());
    }

    #[test]
    fn stabilizer_resyncs_when_hidden_resized_spliced_or_streaming_at_tail() {
        let track = track();
        let viewport = px(400.0);
        let thumb_width = px(5.0);
        let anchor = ScrollAnchor {
            item_ix: 20,
            offset_in_item: Pixels::ZERO,
            item_count: 40,
        };

        let (initial_geo, state) = stabilize_list_geometry(
            None,
            track,
            viewport,
            px(1200.0),
            px(600.0),
            anchor,
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(initial_geo.thumb.size.height, px(100.0));

        // Scroll up while visible holds initial thumb height.
        let (up_geo, state) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            px(3600.0),
            px(2800.0),
            ScrollAnchor {
                item_ix: 15,
                ..anchor
            },
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(up_geo.thumb.size.height, px(100.0));

        // Fading out (visible = false) resyncs to fresh geometry.
        let (hidden_geo, _) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            px(3600.0),
            px(2800.0),
            ScrollAnchor {
                item_ix: 15,
                ..anchor
            },
            thumb_width,
            false,
        )
        .unwrap();
        assert_eq!(hidden_geo.thumb.size.height, px(40.0));

        // Item count splice resyncs even while visible.
        let (spliced_geo, _) = stabilize_list_geometry(
            Some(state),
            track,
            viewport,
            px(3600.0),
            px(2800.0),
            ScrollAnchor {
                item_ix: 15,
                item_count: 42,
                ..anchor
            },
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(spliced_geo.thumb.size.height, px(40.0));

        // Viewport / track resize resyncs even while visible.
        let resized_track = Bounds::new(point(px(500.0), px(100.0)), size(px(11.0), px(300.0)));
        let (resized_geo, _) = stabilize_list_geometry(
            Some(state),
            resized_track,
            px(300.0),
            px(2700.0),
            px(2000.0),
            ScrollAnchor {
                item_ix: 15,
                ..anchor
            },
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(resized_geo.thumb.size.height, px(30.0));

        // Pinned at tail while streaming grows max_offset resyncs thumb height and keeps progress = 1.0.
        let (_, tail_state) = stabilize_list_geometry(
            None,
            track,
            viewport,
            px(1200.0),
            px(1200.0),
            ScrollAnchor {
                item_ix: 40,
                offset_in_item: Pixels::ZERO,
                item_count: 40,
            },
            thumb_width,
            true,
        )
        .unwrap();
        let (stream_geo, _) = stabilize_list_geometry(
            Some(tail_state),
            track,
            viewport,
            px(3600.0),
            px(3600.0),
            ScrollAnchor {
                item_ix: 40,
                offset_in_item: Pixels::ZERO,
                item_count: 40,
            },
            thumb_width,
            true,
        )
        .unwrap();
        assert_eq!(stream_geo.thumb.size.height, px(40.0));
        assert!((stream_geo.thumb.bottom() - track.bottom()).abs() <= px(0.001));
    }

    #[test]
    fn drag_mapping_is_continuous_at_anchor_and_exact_at_ends() {
        let drag = DragState {
            grab_offset: 20.0,
            thumb_height: px(100.0),
            thumb_top_offset: px(180.0),
            anchor_thumb_top: px(180.0),
            anchor_scroll_offset: px(2400.0),
            drag_max_offset: px(3000.0),
        };
        let travel = px(300.0);

        assert_eq!(
            drag_offset_for_thumb_top(px(180.0), travel, &drag),
            px(2400.0)
        );
        assert_eq!(
            drag_offset_for_thumb_top(Pixels::ZERO, travel, &drag),
            Pixels::ZERO
        );
        assert_eq!(drag_offset_for_thumb_top(travel, travel, &drag), px(3000.0));
        assert_eq!(
            drag_offset_for_thumb_top(px(90.0), travel, &drag),
            px(1200.0)
        );
        assert_eq!(
            drag_offset_for_thumb_top(px(240.0), travel, &drag),
            px(2700.0)
        );

        // Post-drag settling absorbs one frame of un-frozen max_offset change without jumping.
        let track = track();
        let anchor = ScrollAnchor {
            item_ix: 25,
            offset_in_item: px(12.0),
            item_count: 40,
        };
        let post_drag_state = StabilizedScroll {
            track_height: track.size.height,
            viewport_height: px(400.0),
            item_count: 40,
            anchor_item_ix: 25,
            anchor_offset_in_item: px(12.0),
            last_offset: px(2400.0),
            last_max_offset: px(3000.0),
            thumb_height: px(100.0),
            progress: 0.6,
            post_drag: true,
        };
        let (settled_geo, next) = stabilize_list_geometry(
            Some(post_drag_state),
            track,
            px(400.0),
            px(3600.0),
            px(2800.0),
            anchor,
            px(5.0),
            true,
        )
        .unwrap();
        assert_eq!(settled_geo.thumb.size.height, px(100.0));
        assert_eq!(settled_geo.thumb.top(), track.top() + px(300.0 * 0.6));
        assert!(!next.post_drag);
    }

    #[test]
    fn reset_clears_baseline_so_surface_replacement_does_not_flash() {
        let state = ScrollbarState::default();
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t1 + Duration::from_secs(1);

        state.hovered.set(true);
        state.fade_wake_armed.set(true);

        state.observe(
            px(4_000.0),
            Some(ScrollAnchor {
                item_ix: 40,
                offset_in_item: Pixels::ZERO,
                item_count: 40,
            }),
            t0,
        );
        state.observe(
            px(3_900.0),
            Some(ScrollAnchor {
                item_ix: 38,
                offset_in_item: Pixels::ZERO,
                item_count: 40,
            }),
            t0,
        );
        assert!(state.last_scroll.get().is_some());

        state.reset();
        assert_eq!(state.last_scroll.get(), None);
        assert_eq!(state.last_offset.get(), None);
        assert_eq!(state.last_anchor.get(), None);
        assert!(state.stabilized.get().is_none());
        assert!(state.hovered.get());
        assert!(state.fade_wake_armed.get());

        // First observation on the replacement surface seeds without flashing.
        state.observe(
            px(1_200.0),
            Some(ScrollAnchor {
                item_ix: 10,
                offset_in_item: Pixels::ZERO,
                item_count: 20,
            }),
            t1,
        );
        assert_eq!(state.last_scroll.get(), None);

        // Anchor movement reveals the bar even when above-viewport expansion keeps pixel offset equal.
        state.observe(
            px(1_200.0),
            Some(ScrollAnchor {
                item_ix: 8,
                offset_in_item: px(5.0),
                item_count: 20,
            }),
            t2,
        );
        assert_eq!(state.last_scroll.get(), Some(t2));
    }

    #[gpui::test]
    fn an_inset_bar_stays_inside_its_box(cx: &mut gpui::TestAppContext) {
        use gpui::{InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _};

        struct Harness(gpui::ScrollHandle, Rc<ScrollbarState>);
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                // The root itself is stretched to the window.
                gpui::div().size_full().child(
                    gpui::div()
                        .relative()
                        .w(px(100.0))
                        .child(
                            gpui::div()
                                .id("content")
                                .w_full()
                                .max_h(px(160.0))
                                .overflow_y_scroll()
                                .track_scroll(&self.0)
                                .child(gpui::div().w_full().h(px(500.0))),
                        )
                        .child(
                            vertical(&self.0, &self.1)
                                .h_auto()
                                .top(px(8.0))
                                .bottom(px(8.0)),
                        ),
                )
            }
        }
        let state = ScrollbarState::new();
        let harness = state.clone();
        let (_, cx) = cx.add_window_view(move |_, _| Harness(gpui::ScrollHandle::new(), harness));
        // The bar learns that there is something to scroll from the last frame.
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        for (y, over_bar) in [(4.0, false), (12.0, true), (148.0, true), (156.0, false)] {
            cx.simulate_mouse_move(gpui::point(px(95.0), px(y)), None, gpui::Modifiers::none());
            assert_eq!(state.engaged(), over_bar, "at {y}");
        }
    }
}
