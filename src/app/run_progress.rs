//! What a scheduled run is doing, and what earlier ones did.
//!
//! A run has no turn in the task's session, so only its result reaches the
//! transcript. Its thread keeps a [`RunLog`] instead and hands the UI finished
//! labels, so a frame only paints them. When the run ends, its steps are saved
//! with its record in `SessionAutomation::recent_runs`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone as _};
use gpui::FollowMode;
use parking_lot::Mutex;

use super::automations::automation_run_outcome_label;
use super::components::{activity_action_label, activity_preview, activity_row_detail};
use super::streaming::{is_same_activity, merge_activity};
use super::transcript_view::{elapsed_label, tabular_figures};
use super::*;
use crate::model::{
    ActivityKind, AutomationRunOutcome, AutomationRunRecord, AutomationRunStep,
    AutomationStepOutcome, DriverEvent,
};
use crate::ui::ActivationExt as _;
use crate::ui::menu::popover;

/// Width of the prompt and the run card on the page of a task that has no
/// results yet.
pub(super) const PAGE_BOX_WIDTH: f32 = 560.0;
/// Rows on that page, before they scroll.
const PAGE_ROWS: usize = 8;
/// Rows between a transcript and the composer, before they scroll.
const DOCKED_ROWS: usize = 5;
/// Rows in the popup of a run that is over, before they scroll.
const POPUP_ROWS: usize = 12;
const STEP_ROW_HEIGHT: f32 = 24.0;
/// Steps that can still be updated. A provider reports on a step until it is
/// complete, and few run at once.
const TRACKED_STEPS: usize = 40;
/// Longest label kept. A row shows one line of it.
const STEP_LABEL_MAX_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum RunPhase {
    /// The provider is starting; nothing has come from it yet.
    #[default]
    Starting,
    Working,
    Thinking,
    Writing,
    WaitingForSubagents,
}

impl RunPhase {
    fn label(self) -> String {
        match self {
            Self::Starting => tr!("automation.run_starting"),
            Self::Working => tr!("transcript.working"),
            Self::Thinking => tr!("transcript.thinking"),
            Self::Writing => tr!("automation.run_writing"),
            Self::WaitingForSubagents => tr!("automation.run_waiting_subagents"),
        }
    }
}

/// One thing the run did, ready to paint.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RunStep {
    action: SharedString,
    detail: SharedString,
    started_at: u64,
    /// When it started, as a local time of day.
    time: SharedString,
    duration_ms: Option<u64>,
    /// `None` while it runs.
    outcome: Option<AutomationStepOutcome>,
}

impl RunStep {
    fn new(activity: &ActivityItem, started_at_ms: u64) -> Self {
        let mut detail = activity_row_detail(activity, false);
        if detail.trim().is_empty() {
            detail = activity_preview(activity);
        }
        let started_at = started_at_ms / 1000;
        Self {
            action: activity_action_label(activity).into(),
            detail: first_line(&detail).into(),
            started_at,
            time: time_of_day(started_at),
            duration_ms: None,
            outcome: activity.complete.then_some(if activity.failed {
                AutomationStepOutcome::Failed
            } else {
                AutomationStepOutcome::Done
            }),
        }
    }

    fn stored(&self) -> AutomationRunStep {
        AutomationRunStep {
            action: self.action.to_string(),
            detail: self.detail.to_string(),
            started_at: self.started_at,
            duration_ms: self.duration_ms,
            outcome: self.outcome.unwrap_or(AutomationStepOutcome::Unfinished),
        }
    }
}

impl From<&AutomationRunStep> for RunStep {
    fn from(step: &AutomationRunStep) -> Self {
        Self {
            action: step.action.clone().into(),
            detail: step.detail.clone().into(),
            started_at: step.started_at,
            time: time_of_day(step.started_at),
            duration_ms: step.duration_ms,
            outcome: Some(step.outcome),
        }
    }
}

fn first_line(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default().trim_end();
    line.chars().take(STEP_LABEL_MAX_CHARS).collect()
}

fn time_of_day(unix_secs: u64) -> SharedString {
    Local
        .timestamp_opt(unix_secs as i64, 0)
        .single()
        .map(|time| time.format("%H:%M:%S").to_string())
        .unwrap_or_default()
        .into()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// A run as the UI last heard of it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct RunProgress {
    phase: RunPhase,
    /// Oldest first.
    steps: Arc<[RunStep]>,
}

#[cfg(test)]
impl RunProgress {
    pub(super) fn phase(&self) -> RunPhase {
        self.phase
    }

    pub(super) fn step_count(&self) -> usize {
        self.steps.len()
    }
}

/// Carries progress from a run's thread to the UI. Only the newest matters,
/// so an unread one is replaced.
#[derive(Clone)]
pub(super) struct RunProgressSlot {
    latest: Arc<Mutex<Option<RunProgress>>>,
    wake: smol::channel::Sender<()>,
}

impl RunProgressSlot {
    pub(super) fn new(wake: smol::channel::Sender<()>) -> Self {
        Self {
            latest: Default::default(),
            wake,
        }
    }

    pub(super) fn take(&self) -> Option<RunProgress> {
        self.latest.lock().take()
    }
}

/// A step a provider may still report on.
struct TrackedStep {
    activity: ActivityItem,
    /// Its place in [`RunLog::steps`].
    index: usize,
    started_at_ms: u64,
}

/// Follows a run's events on its own thread.
pub(super) struct RunLog {
    slot: RunProgressSlot,
    phase: RunPhase,
    steps: Vec<RunStep>,
    tracked: VecDeque<TrackedStep>,
    changed: bool,
    published_at: Option<Instant>,
}

impl RunLog {
    pub(super) fn new(slot: RunProgressSlot) -> Self {
        Self {
            slot,
            phase: RunPhase::default(),
            steps: Vec::new(),
            tracked: VecDeque::new(),
            changed: false,
            published_at: None,
        }
    }

    pub(super) fn set_phase(&mut self, phase: RunPhase) {
        self.changed |= self.phase != phase;
        self.phase = phase;
    }

    /// Takes in an event that says what the run is doing.
    pub(super) fn observe(&mut self, event: DriverEvent) {
        match event {
            DriverEvent::TurnStarted | DriverEvent::ReasoningCompleted { .. } => {
                self.set_phase(RunPhase::Working);
            }
            DriverEvent::ReasoningDelta(_)
            | DriverEvent::ReasoningStarted { .. }
            | DriverEvent::ReasoningBlockDelta { .. } => self.set_phase(RunPhase::Thinking),
            DriverEvent::Activity {
                id,
                kind,
                title,
                detail,
                complete,
            } => self.observe_step(
                ActivityItem::new(id, kind, title, detail, complete),
                now_ms(),
            ),
            DriverEvent::RichActivity(item) => self.observe_step(item, now_ms()),
            _ => {}
        }
    }

    fn observe_step(&mut self, mut item: ActivityItem, now_ms: u64) {
        match item.kind {
            ActivityKind::Reasoning => {
                self.set_phase(if item.complete {
                    RunPhase::Working
                } else {
                    RunPhase::Thinking
                });
                return;
            }
            // Bookkeeping, not something the run did.
            ActivityKind::Plan | ActivityKind::Notice => return,
            _ => {}
        }
        self.set_phase(RunPhase::Working);
        if let Some(known) = self
            .tracked
            .iter_mut()
            .rev()
            .find(|known| is_same_activity(&known.activity, &item))
        {
            merge_activity(&mut known.activity, item);
            let step = &mut self.steps[known.index];
            let mut updated = RunStep::new(&known.activity, known.started_at_ms);
            updated.duration_ms = step.duration_ms.or_else(|| {
                updated.outcome?;
                let finished = match known.activity.finished_at_ms {
                    0 => now_ms,
                    reported => reported,
                };
                Some(finished.saturating_sub(known.started_at_ms))
            });
            drop_content(&mut known.activity);
            self.changed |= *step != updated;
            *step = updated;
            return;
        }
        let started_at_ms = match item.started_at_ms {
            0 => now_ms,
            reported => reported,
        };
        let mut step = RunStep::new(&item, started_at_ms);
        // First heard of when it was over, so only the provider can tell.
        if step.outcome.is_some() && item.finished_at_ms > started_at_ms {
            step.duration_ms = Some(item.finished_at_ms - started_at_ms);
        }
        drop_content(&mut item);
        self.tracked.push_back(TrackedStep {
            activity: item,
            index: self.steps.len(),
            started_at_ms,
        });
        self.steps.push(step);
        self.changed = true;
        if self.tracked.len() > TRACKED_STEPS {
            let finished = self.tracked.iter().position(|step| step.activity.complete);
            self.tracked.remove(finished.unwrap_or(0));
        }
    }

    /// How long until [`Self::publish`] has something it may hand over.
    pub(super) fn next_publish(&self) -> Option<Duration> {
        self.changed.then(|| {
            self.published_at.map_or(Duration::ZERO, |at| {
                STREAM_FRAME_INTERVAL.saturating_sub(at.elapsed())
            })
        })
    }

    /// Hands the UI what changed, no more often than a stream commits.
    pub(super) fn publish(&mut self) {
        if self.next_publish() != Some(Duration::ZERO) {
            return;
        }
        *self.slot.latest.lock() = Some(RunProgress {
            phase: self.phase,
            steps: self.steps.as_slice().into(),
        });
        self.changed = false;
        self.published_at = Some(Instant::now());
        signal_event_pump(&self.slot.wake);
    }

    /// Every step, to be saved with the run's record.
    pub(super) fn into_steps(self) -> Vec<AutomationRunStep> {
        self.steps.iter().map(RunStep::stored).collect()
    }
}

/// Labels need a call's arguments, not what it returned, which may be large.
fn drop_content(item: &mut ActivityItem) {
    item.output = None;
    item.image_urls = Vec::new();
}

/// Steps in a list that scrolls. Clones show the same place in it.
#[derive(Clone)]
struct StepList {
    steps: Arc<[RunStep]>,
    list: ListState,
    scrollbar: Rc<ScrollbarState>,
}

impl StepList {
    fn new(steps: Arc<[RunStep]>) -> Self {
        let list = ListState::new(0, ListAlignment::Top, px(STEP_ROW_HEIGHT * 2.0));
        // The scrollbar counts rows that were never on screen.
        list.reset_with_uniform_height(steps.len(), px(STEP_ROW_HEIGHT));
        Self {
            steps,
            list,
            scrollbar: ScrollbarState::new(),
        }
    }
}

/// The card of the run in flight in the selected task, prepared before a frame
/// renders it.
pub(super) struct RunStepsView {
    run_id: Option<Uuid>,
    steps: StepList,
}

impl RunStepsView {
    pub(super) fn new() -> Self {
        Self {
            run_id: None,
            steps: StepList::new(Arc::default()),
        }
    }

    fn show(&mut self, run_id: Option<Uuid>, steps: Arc<[RunStep]>) {
        if self.run_id != run_id {
            self.run_id = run_id;
            self.steps = StepList::new(steps);
            // Followed until the user scrolls up.
            self.steps.list.set_follow_mode(FollowMode::Tail);
            return;
        }
        let known = self.steps.list.item_count();
        let added = steps.len().saturating_sub(known);
        self.steps.list.splice(known..known, added);
        self.steps.list.set_size_hints(
            known..known + added,
            std::iter::repeat_n(Some(px(STEP_ROW_HEIGHT)), added),
        );
        self.steps.steps = steps;
    }
}

/// The run whose result the message at `index` announces, if its steps are
/// still kept. Such a message stands outside any turn, right before the result.
pub(super) fn announced_run(session: &AgentSession, index: usize) -> Option<&AutomationRunRecord> {
    let automation = session.automation.as_ref()?;
    let message = session.messages.get(index)?;
    let result = session.messages.get(index + 1)?;
    if message.role != MessageRole::System
        || message.turn_id.is_some()
        || result.role != MessageRole::Assistant
        || result.turn_id.is_some()
        // A run that failed posts nothing, so this is about something else.
        || result.error.is_some()
    {
        return None;
    }
    // A result may be posted some time after its run, but always before the
    // next run that has one.
    automation
        .recent_runs
        .iter()
        .rev()
        .find(|run| {
            run.outcome == AutomationRunOutcome::Updated && run.checked_at <= message.created_at
        })
        .filter(|run| !run.steps.is_empty())
}

/// Where the card stands, which decides how much room it may take.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RunProgressPlace {
    TaskPage,
    AboveComposer,
}

impl Raku {
    /// Brings the card's steps up to date. Runs before each frame, and does
    /// nothing unless another run is shown or this one got further.
    pub(super) fn sync_run_steps(&mut self) {
        let (run_id, steps) = self
            .state
            .selected_session
            .and_then(|task| self.run_progress(task))
            .map(|(run_id, _, progress)| (Some(run_id), progress.steps.clone()))
            .unwrap_or_default();
        if self.run_steps.run_id != run_id
            || (run_id.is_some() && !Arc::ptr_eq(&self.run_steps.steps.steps, &steps))
        {
            self.run_steps.show(run_id, steps);
        }
    }

    /// The card for the selected task's run, if one is running.
    pub(super) fn render_run_progress(
        &self,
        place: RunProgressPlace,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let task = self.state.selected_session?;
        let (run_id, started_at, progress) = self.run_progress(task)?;
        let theme = Theme::current(cx);
        let steps = &self.run_steps.steps;
        let rows = match place {
            RunProgressPlace::TaskPage => PAGE_ROWS,
            RunProgressPlace::AboveComposer => DOCKED_ROWS,
        };
        let focus = self.transcript_control_focus("run-steps-list", cx);

        let card = div()
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.raised)
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                run_header(
                    None,
                    progress.phase.label(),
                    unix_time().saturating_sub(started_at),
                    &theme,
                )
                .child(div().flex_1())
                .children(self.render_run_tabs_button(task, run_id, &theme, cx)),
            )
            .when(!steps.steps.is_empty(), |card| {
                let scrolls = steps.steps.len() > rows;
                card.child(render_step_list(
                    steps,
                    rows,
                    scrolls.then_some(&focus),
                    &theme,
                ))
            });

        Some(match place {
            RunProgressPlace::TaskPage => div()
                .mt(px(14.0))
                .w_full()
                .max_w(px(PAGE_BOX_WIDTH))
                .child(card)
                .into_any_element(),
            RunProgressPlace::AboveComposer => div()
                .flex_none()
                .px(px(20.0))
                .pb(px(8.0))
                .child(
                    div()
                        .w_full()
                        .max_w(px(CONTENT_MAX_WIDTH))
                        .mx_auto()
                        .child(card),
                )
                .into_any_element(),
        })
    }

    /// `label` as a button that pops up the steps of a run that is over.
    ///
    /// `key` tells apart labels that lead to runs of the same second.
    pub(super) fn render_run_link(
        &self,
        key: Uuid,
        label: String,
        run: &AutomationRunRecord,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let task = self.state.selected_session?;
        let checked_at = run.checked_at;
        let theme = Theme::current(cx);
        let id = SharedString::from(format!("run-steps-{key}-{checked_at}"));
        let weak = cx.entity().downgrade();
        let menu_id = id.clone();
        let handle = self.menu_handle_with(id.clone(), cx, move |open, window, cx| {
            let Some(this) = weak.upgrade() else { return };
            if !open {
                let composer = this.read(cx).composer.read(cx).focus();
                window.focus(&composer, cx);
                return;
            }
            let Some(menu) = this.read(cx).menus.borrow().get(&menu_id).cloned() else {
                return;
            };
            // The popup joins the dispatch tree after its deferred draw, unless
            // it was dismissed before that.
            window.on_next_frame(move |window, _| {
                window.on_next_frame(move |window, cx| {
                    if menu.is_open() {
                        window.focus(menu.focus_handle(), cx);
                    }
                });
            });
        });
        let open = handle.is_open();
        let trigger = div()
            .id(id.clone())
            .role(gpui::Role::Button)
            .aria_label(format!("{label}, {}", tr!("automation.run_show_steps")))
            .px(px(10.0))
            .py(px(4.0))
            .rounded_full()
            .cursor_default()
            .bg(if open {
                theme.overlay_strong
            } else {
                theme.overlay
            })
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .line_height(sp(16.0))
            .text_color(theme.text_tertiary)
            .focus_ring(theme)
            .hover(|link| link.bg(theme.overlay_strong).text_color(theme.text))
            .when(!open, |link| {
                link.tooltip(Tooltip::text(tr!("automation.run_show_steps")))
            })
            .child(SharedString::from(label));
        let weak = cx.entity().downgrade();
        Some(popover(
            trigger,
            &handle,
            MenuAlign::BelowLeft,
            move |handle, window, cx| {
                weak.update(cx, |this, cx| {
                    this.render_run_popup(task, checked_at, id.clone(), handle, window, cx)
                })
                .ok()
                .flatten()
                .unwrap_or_else(|| div().into_any_element())
            },
        ))
    }

    fn render_run_popup(
        &self,
        task: Uuid,
        checked_at: u64,
        id: SharedString,
        handle: &ContextMenuHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let run = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == task)?
            .automation
            .as_ref()?
            .recent_runs
            .iter()
            .rev()
            .find(|run| run.checked_at == checked_at)?;
        // Lives as long as the popup is open.
        let steps = window
            .use_keyed_state(id, cx, |_, _| {
                StepList::new(run.steps.iter().map(RunStep::from).collect())
            })
            .read(cx)
            .clone();
        let theme = Theme::current(cx);
        let glyph = if run.outcome == AutomationRunOutcome::Failed {
            icon("icons/ant/x-circle.svg", 12.0, theme.danger)
        } else {
            icon(
                "icons/ant/check-circle-filled.svg",
                12.0,
                theme.text_tertiary,
            )
        };
        let width = px(520.0).min(window.viewport_size().width - px(32.0));
        Some(
            div()
                .w(width)
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.menu)
                .shadow_lg()
                .px(px(12.0))
                .py(px(8.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(run_header(
                    Some(glyph),
                    automation_run_outcome_label(run.outcome),
                    run.duration_ms.div_ceil(1000),
                    &theme,
                ))
                .child(render_step_list(
                    &steps,
                    POPUP_ROWS,
                    Some(handle.focus_handle()),
                    &theme,
                ))
                .into_any_element(),
        )
    }

    /// Opens the panel on the run's newest tab. Its tabs open in the
    /// background, so nothing else says that they are there.
    fn render_run_tabs_button(
        &self,
        task: Uuid,
        run_id: Uuid,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.right_panel_visible {
            return None;
        }
        let tabs = self
            .right_panel
            .read(cx)
            .run_tabs(self.state.selected_session, task, run_id);
        let (newest, kind) = *tabs.last()?;
        let focus = self.transcript_control_focus(format!("run-progress-tabs-{task}"), cx);
        let label = tr!("automation.run_show_tabs", count = tabs.len());
        Some(
            div()
                .id("run-progress-tabs")
                .role(gpui::Role::Button)
                .aria_label(label.clone())
                .track_focus(&focus)
                .tab_index(0)
                .focus_ring(theme)
                .h(px(24.0))
                .px(px(8.0))
                .flex_none()
                .rounded(px(5.0))
                .border_1()
                .border_color(theme.border_strong)
                .flex()
                .items_center()
                .gap(px(4.0))
                .cursor_default()
                .text_color(theme.text_secondary)
                .hover(|button| button.bg(theme.overlay))
                .active(|button| button.bg(theme.overlay_strong))
                .child(icon("icons/panel-right.svg", 12.0, theme.text_secondary))
                .child(SharedString::from(label))
                .on_activation(cx, move |this, _, cx| {
                    this.reveal_panel_surface(RightPanelSurface::of_kind(kind, newest), cx);
                })
                .into_any_element(),
        )
    }
}

/// What a run is doing or how it ended, and how long it took.
fn run_header(glyph: Option<gpui::Svg>, title: String, seconds: u64, theme: &Theme) -> Div {
    div()
        .h(px(24.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .text_size(sp(SMALL_UI_FONT_SIZE))
        .line_height(sp(16.0))
        .children(glyph)
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.text)
                .child(SharedString::from(title)),
        )
        .child(elapsed_label(seconds, theme))
}

/// The steps, scrolling once there are more than `rows`. With a `focus`, the
/// keyboard scrolls them too.
fn render_step_list(
    steps: &StepList,
    rows: usize,
    focus: Option<&FocusHandle>,
    theme: &Theme,
) -> AnyElement {
    let list_state = steps.list.clone();
    let keyboard_list = list_state.clone();
    let page = px(STEP_ROW_HEIGHT * (rows - 1) as f32);
    let row_steps = steps.steps.clone();
    let row_theme = *theme;
    div()
        .id("run-steps-list")
        .relative()
        .w_full()
        .h(px(STEP_ROW_HEIGHT * steps.steps.len().min(rows) as f32))
        .rounded(px(5.0))
        .when_some(focus, |element, focus| {
            element
                .track_focus(focus)
                .tab_index(0)
                .focus_ring(theme)
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if event.keystroke.modifiers.modified() {
                        return;
                    }
                    match event.keystroke.key.as_str() {
                        "up" => keyboard_list.scroll_by(px(-STEP_ROW_HEIGHT)),
                        "down" => keyboard_list.scroll_by(px(STEP_ROW_HEIGHT)),
                        "pageup" => keyboard_list.scroll_by(-page),
                        "pagedown" => keyboard_list.scroll_by(page),
                        "home" => keyboard_list.scroll_to(ListOffset::default()),
                        "end" => keyboard_list.scroll_to_end(),
                        _ => return,
                    }
                    window.refresh();
                    cx.stop_propagation();
                })
        })
        .child(
            list(list_state.clone(), move |index, _, _| {
                row_steps.get(index).map_or_else(
                    || div().into_any_element(),
                    |step| run_step_row(step, index, &row_theme),
                )
            })
            .size_full(),
        )
        .child(scrollbar::vertical(&list_state, &steps.scrollbar))
        .into_any_element()
}

/// One step. The glyph's shape carries its state, never color alone.
fn run_step_row(step: &RunStep, index: usize, theme: &Theme) -> AnyElement {
    let glyph = match step.outcome {
        None => crate::ui::motion::spin_slow(icon(
            "icons/loader-circle-bold.svg",
            12.0,
            theme.working(),
        )),
        Some(AutomationStepOutcome::Done) => icon(
            "icons/ant/check-circle-filled.svg",
            12.0,
            theme.text_tertiary,
        )
        .into_any_element(),
        Some(AutomationStepOutcome::Failed) => {
            icon("icons/ant/x-circle.svg", 12.0, theme.danger).into_any_element()
        }
        Some(AutomationStepOutcome::Unfinished) => {
            icon("icons/ant/circle-dashed.svg", 12.0, theme.text_tertiary).into_any_element()
        }
    };
    let took = match step.outcome {
        None => Some(unix_time().saturating_sub(step.started_at)),
        Some(_) => step.duration_ms.map(|duration| duration / 1000),
    }
    // Most steps take no time worth reading.
    .filter(|seconds| *seconds > 0);
    div()
        .id(("run-step", index))
        .w_full()
        .h(px(STEP_ROW_HEIGHT))
        .flex()
        .items_center()
        .gap(px(8.0))
        // Clear of the scrollbar.
        .pr(px(12.0))
        .text_size(sp(SMALL_UI_FONT_SIZE))
        .line_height(sp(16.0))
        .child(glyph)
        .child(
            div()
                .flex_none()
                .text_color(theme.text_tertiary)
                .font_features(tabular_figures())
                .child(step.time.clone()),
        )
        .child(
            div()
                .flex_none()
                .text_color(theme.text_secondary)
                .child(step.action.clone()),
        )
        .child(
            div()
                .id(("run-step-detail", index))
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(theme.text)
                .when(!step.detail.is_empty(), |detail| {
                    detail.tooltip(Tooltip::text(step.detail.clone()))
                })
                .child(step.detail.clone()),
        )
        .when(
            step.outcome == Some(AutomationStepOutcome::Unfinished),
            |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_color(theme.text_tertiary)
                        .child(tr!("automation.run_step_unfinished")),
                )
            },
        )
        .children(took.map(|seconds| elapsed_label(seconds, theme)))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> (RunLog, RunProgressSlot) {
        let (wake, _) = smol::channel::bounded(1);
        let slot = RunProgressSlot::new(wake);
        (RunLog::new(slot.clone()), slot)
    }

    fn command(id: &str, command: Option<&str>, complete: bool) -> DriverEvent {
        let mut item = ActivityItem::new(
            Some(id.into()),
            ActivityKind::Command,
            "Command",
            None,
            complete,
        );
        item.display_target = command.map(str::to_owned);
        DriverEvent::RichActivity(item)
    }

    /// What the UI would be told right now, whenever it was last told.
    fn published(log: &mut RunLog, slot: &RunProgressSlot) -> Option<RunProgress> {
        log.published_at = None;
        log.publish();
        slot.take()
    }

    #[test]
    fn a_step_keeps_its_label_and_place_when_it_finishes() {
        let (mut log, slot) = log();
        log.observe(command("a", Some("cargo test\nsecond line"), false));
        log.observe(command("b", Some("ls"), false));
        let progress = published(&mut log, &slot).unwrap();
        assert_eq!(progress.phase, RunPhase::Working);
        assert_eq!(progress.steps[0].detail, "cargo test");
        assert_eq!(progress.steps[0].outcome, None);

        // Providers leave the command out of the result.
        let mut done = command("a", None, true);
        if let DriverEvent::RichActivity(item) = &mut done {
            item.failed = true;
            item.output = Some("a long log".into());
        }
        log.observe(done);
        let progress = published(&mut log, &slot).unwrap();
        assert_eq!(progress.steps.len(), 2);
        assert_eq!(progress.steps[0].detail, "cargo test");
        assert_eq!(
            progress.steps[0].outcome,
            Some(AutomationStepOutcome::Failed)
        );
        assert_eq!(progress.steps[1].outcome, None);
        assert!(
            log.tracked
                .iter()
                .all(|step| step.activity.output.is_none())
        );

        // What still ran at the end is saved as such.
        let saved = log.into_steps();
        assert_eq!(saved[0].outcome, AutomationStepOutcome::Failed);
        assert!(saved[0].duration_ms.is_some());
        assert_eq!(saved[1].outcome, AutomationStepOutcome::Unfinished);
        assert_eq!(saved[1].duration_ms, None);
    }

    #[test]
    fn thinking_and_plans_are_no_steps() {
        let (mut log, slot) = log();
        log.observe(DriverEvent::ReasoningDelta("Hm".into()));
        assert_eq!(
            published(&mut log, &slot).unwrap().phase,
            RunPhase::Thinking
        );
        for kind in [ActivityKind::Plan, ActivityKind::Reasoning] {
            log.observe(DriverEvent::RichActivity(ActivityItem::new(
                None, kind, "x", None, true,
            )));
        }
        let progress = published(&mut log, &slot).unwrap();
        assert_eq!(progress.phase, RunPhase::Working);
        assert!(progress.steps.is_empty());
    }

    #[test]
    fn a_long_run_keeps_every_step_and_updates_the_right_one() {
        let (mut log, slot) = log();
        log.observe(command("server", Some("serve"), false));
        for index in 0..100 {
            log.observe(command(&index.to_string(), Some("ls"), true));
        }
        assert_eq!(log.tracked.len(), TRACKED_STEPS);
        // The one still running is updated in place, not added again.
        log.observe(command("server", None, true));
        let progress = published(&mut log, &slot).unwrap();
        assert_eq!(progress.steps.len(), 101);
        assert_eq!(progress.steps[0].detail, "serve");
        assert_eq!(progress.steps[0].outcome, Some(AutomationStepOutcome::Done));
    }

    #[test]
    fn steps_are_timed_by_the_provider_or_else_by_when_they_were_heard_of() {
        let item = |id: &str, complete, started, finished| {
            let mut item = ActivityItem::new(
                Some(id.into()),
                ActivityKind::Command,
                "make",
                None,
                complete,
            );
            (item.started_at_ms, item.finished_at_ms) = (started, finished);
            item
        };
        let (mut log, _) = log();
        log.observe_step(item("heard", false, 0, 0), 10_000);
        log.observe_step(item("heard", true, 0, 0), 12_500);
        // A later report does not stretch it.
        log.observe_step(item("heard", true, 0, 0), 60_000);
        log.observe_step(item("told", false, 20_000, 0), 21_000);
        log.observe_step(item("told", true, 20_000, 23_000), 29_000);
        log.observe_step(item("late", true, 0, 0), 30_000);
        let times = log
            .into_steps()
            .iter()
            .map(|step| (step.started_at, step.duration_ms))
            .collect::<Vec<_>>();
        assert_eq!(times, [(10, Some(2_500)), (20, Some(3_000)), (30, None)]);
    }

    #[test]
    fn the_card_follows_a_run_and_starts_over_with_the_next() {
        let steps = |count: usize| -> Arc<[RunStep]> {
            (0..count)
                .map(|index| {
                    RunStep::new(
                        &ActivityItem::new(
                            Some(index.to_string()),
                            ActivityKind::Command,
                            "ls",
                            None,
                            true,
                        ),
                        1_000,
                    )
                })
                .collect()
        };
        let run = Uuid::new_v4();
        let mut view = RunStepsView::new();
        view.show(Some(run), steps(3));
        assert!(view.steps.list.is_following_tail());

        view.steps.list.scroll_to(ListOffset::default());
        view.show(Some(run), steps(9));
        assert_eq!(view.steps.list.item_count(), 9);
        assert_eq!(view.steps.list.logical_scroll_top().item_ix, 0);

        view.show(Some(Uuid::new_v4()), steps(2));
        assert_eq!(view.steps.list.item_count(), 2);
        assert!(view.steps.list.is_following_tail());
        view.show(None, Arc::default());
        assert_eq!(view.steps.list.item_count(), 0);
    }

    #[test]
    fn a_result_leads_to_the_run_it_came_from() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let mut automation = crate::model::SessionAutomation::new(
            "Check".into(),
            crate::model::AutomationSchedule::EveryMinutes { minutes: 30 },
            crate::model::AutomationDeliveryMode::Always,
            ProviderKind::Codex,
            None,
            None,
            crate::model::AutomationAccessMode::ReadOnly,
            1,
        );
        let step = AutomationRunStep {
            action: "Run".into(),
            detail: "ls".into(),
            started_at: 1,
            duration_ms: None,
            outcome: AutomationStepOutcome::Done,
        };
        for (at, outcome, steps) in [
            (100, AutomationRunOutcome::Updated, vec![]),
            (200, AutomationRunOutcome::Updated, vec![step.clone()]),
            (300, AutomationRunOutcome::NoUpdate, vec![step.clone()]),
            (400, AutomationRunOutcome::Updated, vec![step]),
        ] {
            automation.record_run(at, 1, outcome, None, None, None);
            automation.record_steps(steps);
        }
        session.automation = Some(automation);
        let mut push = |role, created_at| {
            let mut message = Message::new(role, "x");
            message.created_at = created_at;
            session.messages.push(message);
        };
        // From before the first run kept, without steps, posted late after a
        // run that found nothing, and posted at once.
        for posted_at in [50, 100, 350, 400] {
            push(MessageRole::System, posted_at);
            push(MessageRole::Assistant, posted_at);
        }
        // Other notices announce nothing, not even before an error.
        push(MessageRole::System, 500);
        push(MessageRole::User, 500);
        push(MessageRole::System, 500);
        session.push_error_message("x", None);

        let runs = (0..session.messages.len())
            .map(|index| announced_run(&session, index).map(|run| run.checked_at))
            .collect::<Vec<_>>();
        let mut expected = vec![None; 12];
        expected[4] = Some(200);
        expected[6] = Some(400);
        assert_eq!(runs, expected);
    }

    #[test]
    fn the_ui_hears_only_of_changes_and_not_too_often() {
        let (mut log, slot) = log();
        log.publish();
        assert_eq!(slot.take(), None);

        log.set_phase(RunPhase::Writing);
        log.publish();
        assert!(slot.take().is_some());
        log.set_phase(RunPhase::Writing);
        assert_eq!(log.next_publish(), None);

        log.set_phase(RunPhase::Working);
        assert!(log.next_publish().unwrap() > Duration::ZERO);
        log.publish();
        assert_eq!(slot.take(), None);
        assert_eq!(published(&mut log, &slot).unwrap().phase, RunPhase::Working);
    }
}
