//! The activity calendar: a heatmap of prompts per day, opened from the session
//! list's header, whose selected days narrow that list.
//!
//! Prompt counts are fetched and assigned to local days off-thread. The per-day
//! totals follow the list's project filter and are rebuilt with the sidebar's
//! row snapshot, so a frame only paints numbers that are already in memory.

use chrono::{Datelike, Days, Months, NaiveDate, TimeZone};
use gpui::{BorderStyle, relative};
use raku_protocol::persistence::PromptActivity;

use super::*;
use crate::ui::ActivationExt as _;

const MENU_ID: &str = "activity-calendar";
/// Half a year fits beside a narrow sidebar with comfortable targets.
const WEEKS: u64 = 26;
/// Weeks moved by one press of the paging buttons, so half the grid stays.
const PAGE_WEEKS: u64 = 13;
/// A day's hit area. The painted square leaves `DAY_GAP` of it empty.
const DAY_PITCH: f32 = 15.0;
const DAY_GAP: f32 = 3.0;
const WEEKDAY_WIDTH: f32 = 32.0;
const MONTH_HEIGHT: f32 = 16.0;
const GRID_WIDTH: f32 = WEEKS as f32 * DAY_PITCH;
const GRID_HEIGHT: f32 = 7.0 * DAY_PITCH;

/// Inclusive run of local days.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DayRange {
    first: NaiveDate,
    last: NaiveDate,
}

impl DayRange {
    fn between(a: NaiveDate, b: NaiveDate) -> Self {
        Self {
            first: a.min(b),
            last: a.max(b),
        }
    }

    /// The `days` days ending on `today`.
    fn ending(today: NaiveDate, days: u64) -> Self {
        Self {
            first: today - Days::new(days - 1),
            last: today,
        }
    }

    fn contains(self, day: NaiveDate) -> bool {
        (self.first..=self.last).contains(&day)
    }

    fn label(self, today: NaiveDate) -> String {
        if self.first == self.last {
            return day_label(self.first, today);
        }
        format!(
            "{} – {}",
            day_label(self.first, today),
            day_label(self.last, today)
        )
    }
}

/// "Dec 7", with the year when it is not the current one.
fn day_label(day: NaiveDate, today: NaiveDate) -> String {
    let current = day.year() == today.year();
    match (crate::i18n::uses_east_asian_date_format(), current) {
        (true, true) => format!("{}月{}日", day.month(), day.day()),
        (true, false) => format!("{}年{}月{}日", day.year(), day.month(), day.day()),
        (false, true) => day.format("%b %-d").to_string(),
        (false, false) => day.format("%b %-d, %Y").to_string(),
    }
}

fn month_label(day: NaiveDate) -> String {
    if crate::i18n::uses_east_asian_date_format() {
        format!("{}月", day.month())
    } else {
        day.format("%b").to_string()
    }
}

fn monday(day: NaiveDate) -> NaiveDate {
    day - Days::new(day.weekday().num_days_from_monday().into())
}

/// The selected days, with the instants they span resolved once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DateFilter {
    days: DayRange,
    start: i64,
    end: i64,
}

impl DateFilter {
    fn new<Tz: TimeZone>(days: DayRange, timezone: &Tz) -> Self {
        Self {
            days,
            start: sidebar::local_day_start(timezone, days.first),
            end: sidebar::local_day_start(timezone, days.last + Days::new(1)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Total {
    prompts: u32,
    sessions: u32,
}

impl Total {
    fn label(self) -> String {
        let prompts = match self.prompts {
            1 => tr!("activity_calendar.prompts_one"),
            count => tr!("activity_calendar.prompts", count = count),
        };
        let sessions = match self.sessions {
            1 => tr!("activity_calendar.sessions_one"),
            count => tr!("activity_calendar.sessions", count = count),
        };
        format!("{prompts} · {sessions}")
    }
}

/// Per-day totals of the sessions in the current list.
#[derive(Debug, Default)]
struct Totals {
    days: HashMap<NaiveDate, Total>,
    /// Upper bounds of the first three shades: quartiles of the active days,
    /// so one exceptional day does not wash out all the others.
    quartiles: [u32; 3],
    oldest: Option<NaiveDate>,
    /// Every session that passes the date filter, and its prompts within it.
    selected: Total,
}

impl Totals {
    fn day(&self, day: NaiveDate) -> Total {
        self.days.get(&day).copied().unwrap_or_default()
    }

    /// 0 for a day without prompts, then 1 to 4.
    fn shade(&self, day: NaiveDate) -> usize {
        match self.day(day).prompts {
            0 => 0,
            prompts => 1 + self.quartiles.iter().filter(|top| prompts > **top).count(),
        }
    }
}

type SessionDays = HashMap<Uuid, Vec<(NaiveDate, u32)>>;

/// Assign prompt counts to local days.
fn session_days<Tz: TimeZone>(activity: &[PromptActivity], timezone: &Tz) -> SessionDays {
    let mut sessions = SessionDays::new();
    for slice in activity {
        let Some(at) = timezone.timestamp_opt(slice.at, 0).earliest() else {
            continue;
        };
        let day = at.date_naive();
        let days = sessions.entry(slice.session_id).or_default();
        match days.iter_mut().find(|(existing, _)| *existing == day) {
            Some((_, prompts)) => *prompts += slice.prompts,
            None => days.push((day, slice.prompts)),
        }
    }
    sessions
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum LoadState {
    #[default]
    Loading,
    Ready,
    Failed,
}

#[derive(Default)]
pub(super) struct ActivityCalendar {
    open: bool,
    sessions: SessionDays,
    load: LoadState,
    /// Moves when `sessions` changes, for the sidebar's row fingerprint.
    revision: u64,
    /// The latest fetch; an older one must not overwrite its result.
    request: u64,
    filter: Option<DateFilter>,
    totals: RefCell<Rc<Totals>>,
    /// Resolved when the calendar opens.
    today: NaiveDate,
    /// Monday of the rightmost column.
    last_week: NaiveDate,
    /// Where the selected range started; extending keeps this end.
    anchor: Option<NaiveDate>,
    /// Day under the keyboard cursor.
    cursor: Option<NaiveDate>,
    hovered: Option<NaiveDate>,
    dragging: bool,
    grid: Rc<Cell<Bounds<Pixels>>>,
}

impl ActivityCalendar {
    pub(super) fn is_filtering(&self) -> bool {
        self.filter.is_some()
    }

    pub(super) fn fingerprint(&self) -> u64 {
        let (start, end) = self
            .filter
            .map_or((0, 0), |filter| (filter.start as u64, filter.end as u64));
        let state = u64::from(self.open) << 1 | u64::from(self.filter.is_some());
        transcript::mix(
            transcript::mix(transcript::mix(state, self.revision), start),
            end,
        )
    }

    /// Narrow a list to the selected days, refreshing the totals on the way.
    pub(super) fn apply(&self, members: &mut Vec<&AgentSession>) {
        let mut totals = Totals::default();
        if self.open {
            for session in members.iter() {
                for (day, prompts) in self.sessions.get(&session.id).into_iter().flatten() {
                    let total = totals.days.entry(*day).or_default();
                    total.prompts += prompts;
                    total.sessions += 1;
                }
            }
            let mut counts: Vec<_> = totals.days.values().map(|total| total.prompts).collect();
            counts.sort_unstable();
            if !counts.is_empty() {
                totals.quartiles = [1, 2, 3].map(|part| counts[(counts.len() - 1) * part / 4]);
            }
            totals.oldest = totals.days.keys().min().copied();
        }
        if let Some(filter) = self.filter {
            members.retain(|session| self.matches(session, filter));
            totals.selected = Total {
                prompts: members
                    .iter()
                    .filter_map(|session| self.sessions.get(&session.id))
                    .flatten()
                    .filter(|(day, _)| filter.days.contains(*day))
                    .map(|(_, prompts)| prompts)
                    .sum(),
                sessions: members.len() as u32,
            };
        }
        *self.totals.borrow_mut() = Rc::new(totals);
    }

    /// Active on a selected day. The session's own recency also counts, which
    /// covers prompts sent since the counts were fetched.
    fn matches(&self, session: &AgentSession, filter: DateFilter) -> bool {
        let recency = i64::try_from(sidebar::sidebar_session_timestamp(session));
        recency.is_ok_and(|at| (filter.start..filter.end).contains(&at))
            || self
                .sessions
                .get(&session.id)
                .is_some_and(|days| days.iter().any(|(day, _)| filter.days.contains(*day)))
    }

    fn first_day(&self) -> NaiveDate {
        self.last_week - Days::new((WEEKS - 1) * 7)
    }

    fn can_page_back(&self) -> bool {
        let oldest = self.totals.borrow().oldest;
        oldest.is_some_and(|oldest| oldest < self.first_day())
    }

    fn can_page_forward(&self) -> bool {
        self.last_week < monday(self.today)
    }

    fn page(&mut self, back: bool) {
        if back && self.can_page_back() {
            self.last_week = self.last_week - Days::new(PAGE_WEEKS * 7);
        } else if !back && self.can_page_forward() {
            self.last_week = (self.last_week + Days::new(PAGE_WEEKS * 7)).min(monday(self.today));
        }
        self.hovered = None;
    }

    /// Scroll the grid just far enough to show `day`.
    fn reveal(&mut self, day: NaiveDate) {
        if day < self.first_day() {
            self.last_week = monday(day) + Days::new((WEEKS - 1) * 7);
        } else if monday(day) > self.last_week {
            self.last_week = monday(day);
        }
    }

    /// The day at a window position, if it is on the grid and not in the future.
    fn day_at(&self, position: Point<Pixels>) -> Option<NaiveDate> {
        let bounds = self.grid.get();
        if !bounds.contains(&position) {
            return None;
        }
        let week = (f32::from(position.x - bounds.left()) / DAY_PITCH) as u64;
        let weekday = (f32::from(position.y - bounds.top()) / DAY_PITCH) as u64;
        let day = self.first_day() + Days::new(week.min(WEEKS - 1) * 7 + weekday.min(6));
        (day <= self.today).then_some(day)
    }

    /// Where an arrow key moves the cursor. The first press only shows it.
    fn moved_cursor(&self, key: &str) -> Option<NaiveDate> {
        let Some(cursor) = self.cursor else {
            let start = self.filter.map_or(self.today, |filter| filter.days.last);
            return matches!(key, "left" | "right" | "up" | "down" | "home" | "end")
                .then_some(start.min(self.today));
        };
        let day = match key {
            "left" => cursor - Days::new(7),
            "right" => cursor + Days::new(7),
            "up" => cursor - Days::new(1),
            "down" => cursor + Days::new(1),
            "home" => monday(cursor),
            "end" => monday(cursor) + Days::new(6),
            _ => return None,
        };
        Some(day.min(self.today))
    }

    /// One line about what is pointed at, or else what is selected.
    fn detail(&self) -> String {
        match self.load {
            LoadState::Loading => return tr!("activity_calendar.loading"),
            LoadState::Failed => return tr!("activity_calendar.failed"),
            LoadState::Ready => {}
        }
        let totals = self.totals.borrow();
        if !self.dragging
            && let Some(day) = self.hovered.or(self.cursor)
        {
            return format!(
                "{} · {}",
                day_label(day, self.today),
                totals.day(day).label()
            );
        }
        match self.filter {
            Some(filter) => format!(
                "{} · {}",
                filter.days.label(self.today),
                totals.selected.label()
            ),
            None => tr!("activity_calendar.hint"),
        }
    }
}

/// Shades of one hue. Mixing into the card keeps more activity further from
/// the background in both themes.
fn shade_color(theme: &Theme, shade: usize) -> Hsla {
    match shade {
        0 => theme.overlay_strong,
        1 => theme.gauge.opacity(0.34),
        2 => theme.gauge.opacity(0.54),
        3 => theme.gauge.opacity(0.76),
        _ => theme.gauge,
    }
}

impl Raku {
    /// Redraw the session column alone; the transcript does not depend on it.
    fn notify_sidebar(&self, cx: &mut Context<Self>) {
        self.sidebar_pane.update(cx, |_, cx| cx.notify());
    }

    pub(super) fn refresh_activity(&mut self, cx: &mut Context<Self>) {
        self.activity_calendar.request += 1;
        let request = self.activity_calendar.request;
        let fetch = self.store.prompt_activity();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { fetch().map(|activity| session_days(&activity, &Local)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let calendar = &mut this.activity_calendar;
                if calendar.request != request {
                    return;
                }
                match result {
                    Ok(sessions) => {
                        if calendar.load == LoadState::Ready && calendar.sessions == sessions {
                            return;
                        }
                        calendar.sessions = sessions;
                        calendar.load = LoadState::Ready;
                        calendar.revision += 1;
                    }
                    // Counts from an earlier fetch are still worth showing.
                    Err(_) if calendar.load == LoadState::Ready => return,
                    Err(_) => calendar.load = LoadState::Failed,
                }
                this.notify_sidebar(cx);
            });
        })
        .detach();
    }

    fn activity_calendar_toggled(&mut self, open: bool, cx: &mut Context<Self>) {
        let calendar = &mut self.activity_calendar;
        calendar.open = open;
        calendar.cursor = None;
        calendar.hovered = None;
        calendar.dragging = false;
        if open {
            if calendar.load == LoadState::Failed {
                calendar.load = LoadState::Loading;
            }
            calendar.today = Local::now().date_naive();
            calendar.last_week = monday(calendar.today);
            if let Some(filter) = calendar.filter {
                calendar.reveal(filter.days.first);
            }
            self.refresh_activity(cx);
        }
        cx.notify();
    }

    fn set_activity_filter(&mut self, days: Option<DayRange>, cx: &mut Context<Self>) {
        let filter = days.map(|days| DateFilter::new(days, &Local));
        if self.activity_calendar.filter == filter {
            return;
        }
        self.activity_calendar.filter = filter;
        if filter.is_none() {
            self.activity_calendar.anchor = None;
        }
        // Every remembered position was measured in the previous list.
        self.navigation.history_offsets.borrow_mut().clear();
        self.sidebar_list_state.scroll_to(ListOffset::default());
        self.notify_sidebar(cx);
    }

    fn clear_activity_filter(&mut self, cx: &mut Context<Self>) {
        self.set_activity_filter(None, cx);
        if let Some(session_id) = self.state.selected_session {
            self.reveal_sidebar_session(session_id);
        }
    }

    /// Select `day`, or the days from the current anchor through it.
    fn select_activity_day(&mut self, day: NaiveDate, extend: bool, cx: &mut Context<Self>) {
        let anchor = match self.activity_calendar.anchor {
            Some(anchor) if extend => anchor,
            _ => day,
        };
        self.activity_calendar.anchor = Some(anchor);
        self.set_activity_filter(Some(DayRange::between(anchor, day)), cx);
    }

    fn activity_grid_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt || modifiers.function {
            return;
        }
        let calendar = &mut self.activity_calendar;
        match event.keystroke.key.as_str() {
            "enter" | "space" => {
                let day = calendar.cursor.unwrap_or(calendar.today);
                calendar.cursor = Some(day);
                self.select_activity_day(day, modifiers.shift, cx);
            }
            "pageup" => calendar.page(true),
            "pagedown" => calendar.page(false),
            key => {
                let Some(day) = calendar.moved_cursor(key) else {
                    return;
                };
                let previous = calendar.cursor.replace(day);
                calendar.hovered = None;
                calendar.reveal(day);
                if modifiers.shift {
                    calendar.anchor = calendar.anchor.or(previous);
                    self.select_activity_day(day, true, cx);
                }
            }
        }
        self.notify_sidebar(cx);
        cx.stop_propagation();
    }

    /// The calendar button and its popover, which opens toward `align`.
    pub(super) fn render_activity_calendar(
        &self,
        align: MenuAlign,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle_with(MENU_ID, cx, move |open, window, cx| {
            let focus = weak
                .update(cx, |this, cx| {
                    this.activity_calendar_toggled(open, cx);
                    if open {
                        let menus = this.menus.borrow();
                        menus.get(MENU_ID).map(|menu| menu.focus_handle().clone())
                    } else {
                        Some(this.composer.read(cx).focus())
                    }
                })
                .ok()
                .flatten();
            let Some(focus) = focus else { return };
            if open {
                // The card joins the dispatch tree after its deferred draw.
                window.on_next_frame(move |window, _| {
                    window.on_next_frame(move |window, cx| window.focus(&focus, cx));
                });
            } else {
                window.focus(&focus, cx);
            }
        });
        let open = handle.is_open();
        let filtering = self.activity_calendar.is_filtering();
        let trigger = div()
            .id("activity-calendar-button")
            .role(gpui::Role::Button)
            .aria_label(tr!("activity_calendar.title"))
            .size(px(sidebar::TITLEBAR_BUTTON_SIZE))
            .flex_none()
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .hover(|element| element.bg(theme.overlay))
            .active(|element| element.bg(theme.overlay_strong))
            .when(open, |element| element.bg(theme.overlay_strong))
            .when(!open, |element| {
                element.tooltip(Tooltip::text(tr!("activity_calendar.title")))
            })
            .child(icon(
                "icons/ant/calendar.svg",
                17.0,
                if filtering { theme.accent } else { theme.text },
            ));
        let weak = cx.entity().downgrade();
        popover(trigger, &handle, align, move |handle, _, cx| {
            weak.update(cx, |this, cx| {
                this.activity_calendar_panel(handle.focus_handle(), cx)
            })
            .unwrap_or_else(|_| div().into_any_element())
        })
    }

    /// The active date filter, shown above the list it narrows.
    pub(super) fn render_activity_filter(&self, cx: &mut Context<Self>) -> Option<Div> {
        let calendar = &self.activity_calendar;
        let filter = calendar.filter?;
        let theme = Theme::current(cx);
        let sessions = match calendar.totals.borrow().selected.sessions {
            1 => tr!("activity_calendar.sessions_one"),
            count => tr!("activity_calendar.sessions", count = count),
        };
        Some(
            div()
                .flex_none()
                .mx(px(10.0))
                .my(px(6.0))
                .h(px(28.0))
                .pl(px(9.0))
                .pr(px(3.0))
                .rounded(px(7.0))
                .bg(theme.overlay)
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(sp(12.0))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.text)
                        .child(filter.days.label(calendar.today)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.text_secondary)
                        .child(sessions),
                )
                .child(
                    div()
                        .id("activity-filter-clear")
                        .role(gpui::Role::Button)
                        .aria_label(tr!("activity_calendar.clear"))
                        .tab_index(0)
                        .size(px(22.0))
                        .flex_none()
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_default()
                        .focus_visible(|style| style.border_1().border_color(theme.accent))
                        .hover(|element| element.bg(theme.overlay_strong))
                        .tooltip(Tooltip::text(tr!("activity_calendar.clear")))
                        .child(icon("icons/ant/x.svg", 13.0, theme.text_secondary))
                        .on_activation(cx, |this, _, cx| this.clear_activity_filter(cx)),
                ),
        )
    }

    fn activity_calendar_panel(&self, focus: &FocusHandle, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let calendar = &self.activity_calendar;
        let today = calendar.today;
        let selected = calendar.filter.map(|filter| filter.days);

        let period = {
            let (first, last) = (calendar.first_day(), calendar.last_week + Days::new(6));
            let last = last.min(today);
            let label = |day: NaiveDate| {
                if crate::i18n::uses_east_asian_date_format() {
                    format!("{}年{}月", day.year(), day.month())
                } else {
                    day.format("%b %Y").to_string()
                }
            };
            format!("{} – {}", label(first), label(last))
        };
        let page_button = |id: &'static str, back: bool, cx: &mut Context<Self>| {
            let (glyph, label, enabled) = if back {
                (
                    "icons/ant/chevron-left.svg",
                    tr!("activity_calendar.earlier"),
                    calendar.can_page_back(),
                )
            } else {
                (
                    "icons/ant/chevron-right.svg",
                    tr!("activity_calendar.later"),
                    calendar.can_page_forward(),
                )
            };
            div()
                .id(id)
                .role(gpui::Role::Button)
                .aria_label(label.clone())
                .size(px(24.0))
                .flex_none()
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_default()
                .child(icon(
                    glyph,
                    14.0,
                    if enabled {
                        theme.text_secondary
                    } else {
                        theme.text_ghost
                    },
                ))
                .when(enabled, |button| {
                    button
                        .tab_index(0)
                        .focus_visible(|style| style.border_1().border_color(theme.accent))
                        .hover(|style| style.bg(theme.overlay))
                        .tooltip(Tooltip::text(label))
                        .on_activation(cx, move |this, _, cx| {
                            this.activity_calendar.page(back);
                            this.notify_sidebar(cx);
                        })
                })
        };
        let header = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(self.session_list_title()),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(theme.text_secondary)
                    .child(period),
            )
            .child(page_button("activity-calendar-earlier", true, cx))
            .child(page_button("activity-calendar-later", false, cx));

        let presets = [
            ("activity-today", tr!("activity_calendar.today"), 1),
            ("activity-week", tr!("activity_calendar.last_7_days"), 7),
            ("activity-month", tr!("activity_calendar.last_30_days"), 30),
        ];
        let chip = |id: &'static str, label: String, active: bool| {
            div()
                .id(id)
                .role(gpui::Role::Button)
                .tab_index(0)
                .h(px(24.0))
                .px(px(9.0))
                .flex_none()
                .rounded(px(6.0))
                .border_1()
                .border_color(if active {
                    theme.text_secondary
                } else {
                    theme.border
                })
                .flex()
                .items_center()
                .cursor_default()
                .text_color(if active {
                    theme.text
                } else {
                    theme.text_secondary
                })
                .when(active, |chip| {
                    chip.bg(theme.overlay_strong)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .focus_visible(|style| style.border_color(theme.accent))
                .hover(|style| style.bg(theme.overlay))
                .child(label)
        };
        let mut shortcuts = div().flex().items_center().gap(px(6.0));
        for (id, label, days) in presets {
            let range = DayRange::ending(today, days);
            shortcuts = shortcuts.child(chip(id, label, selected == Some(range)).on_activation(
                cx,
                move |this, _, cx| {
                    let calendar = &mut this.activity_calendar;
                    calendar.anchor = Some(range.first);
                    calendar.cursor = None;
                    calendar.last_week = monday(calendar.today);
                    this.set_activity_filter(Some(range), cx);
                    this.notify_sidebar(cx);
                },
            ));
        }
        if selected.is_some() {
            shortcuts = shortcuts.child(div().flex_1()).child(
                chip("activity-clear", tr!("activity_calendar.clear"), false).on_activation(
                    cx,
                    |this, window, cx| {
                        this.clear_activity_filter(cx);
                        // This button is about to go; keep the keyboard here.
                        let menu = this.menus.borrow().get(MENU_ID).cloned();
                        if let Some(menu) = menu {
                            window.focus(menu.focus_handle(), cx);
                        }
                    },
                ),
            );
        }

        let legend = (0..=4).fold(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(3.0))
                .child(div().mr(px(2.0)).child(tr!("activity_calendar.less"))),
            |legend, shade| {
                legend.child(
                    div()
                        .size(px(10.0))
                        .rounded(px(2.5))
                        .bg(shade_color(&theme, shade)),
                )
            },
        );
        let footer = div()
            .flex()
            .items_center()
            .gap(px(12.0))
            .text_color(theme.text_secondary)
            .child(div().flex_1().min_w_0().truncate().child(calendar.detail()))
            .child(legend.child(div().ml(px(2.0)).child(tr!("activity_calendar.more"))));

        div()
            .id("activity-calendar-panel")
            .tab_group()
            .p(px(14.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(if theme.is_dark {
                theme.raised
            } else {
                theme.surface
            })
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .text_size(sp(12.0))
            .on_key_down(|event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "tab" {
                    if event.keystroke.modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    cx.stop_propagation();
                }
            })
            .child(header)
            .child(shortcuts)
            .child(self.activity_grid(focus, &theme, cx))
            .child(footer)
            .into_any_element()
    }

    fn activity_grid(
        &self,
        focus: &FocusHandle,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let calendar = &self.activity_calendar;
        let first = calendar.first_day();
        let today = calendar.today;
        let small = |text: String| {
            div()
                .absolute()
                .whitespace_nowrap()
                .text_size(sp(10.5))
                .line_height(relative(1.0))
                .text_color(theme.text_secondary)
                .child(text)
        };

        let mut months = div().relative().h(px(MONTH_HEIGHT)).w(px(GRID_WIDTH));
        for (week, label) in month_columns(first, today) {
            months = months.child(small(label).top_0().left(px(week as f32 * DAY_PITCH)));
        }
        let mut weekdays = div()
            .relative()
            .flex_none()
            .w(px(WEEKDAY_WIDTH))
            .h(px(GRID_HEIGHT));
        for (row, label) in [
            (0, tr!("activity_calendar.monday")),
            (2, tr!("activity_calendar.wednesday")),
            (4, tr!("activity_calendar.friday")),
        ] {
            weekdays = weekdays.child(small(label).left_0().top(px(row as f32 * DAY_PITCH + 1.0)));
        }

        let totals = calendar.totals.borrow().clone();
        let selected = calendar.filter.map(|filter| filter.days);
        let cursor = calendar.cursor;
        let grid = calendar.grid.clone();
        let colors: [Hsla; 5] = std::array::from_fn(|shade| shade_color(theme, shade));
        let (ring, cursor_ring) = (theme.text, theme.accent);
        let days = canvas(
            move |bounds, _, _| grid.set(bounds),
            move |bounds, _, window, _| {
                for (index, day) in first.iter_days().take(WEEKS as usize * 7).enumerate() {
                    if day > today {
                        break;
                    }
                    let origin = bounds.origin
                        + point(
                            px((index / 7) as f32 * DAY_PITCH),
                            px((index % 7) as f32 * DAY_PITCH),
                        );
                    let square = Bounds::new(
                        origin,
                        gpui::size(px(DAY_PITCH - DAY_GAP), px(DAY_PITCH - DAY_GAP)),
                    );
                    let (width, border) = if cursor == Some(day) {
                        (px(2.0), cursor_ring)
                    } else if selected.is_some_and(|days| days.contains(day)) {
                        (px(1.0), ring)
                    } else {
                        (px(0.0), gpui::transparent_black())
                    };
                    window.paint_quad(gpui::quad(
                        square,
                        px(2.5),
                        colors[totals.shade(day)],
                        width,
                        border,
                        BorderStyle::Solid,
                    ));
                }
            },
        )
        .size_full();

        div()
            .id("activity-calendar-grid")
            .role(gpui::Role::Grid)
            .aria_label(tr!("activity_calendar.title"))
            .track_focus(focus)
            .tab_index(0)
            .mx(px(-4.0))
            .p(px(3.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|style| style.border_color(theme.accent))
            .on_key_down(cx.listener(Self::activity_grid_key))
            .child(div().pl(px(WEEKDAY_WIDTH)).child(months))
            .child(
                div().flex().child(weekdays).child(
                    div()
                        .id("activity-calendar-days")
                        .flex_none()
                        .w(px(GRID_WIDTH))
                        .h(px(GRID_HEIGHT))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                let Some(day) = this.activity_calendar.day_at(event.position)
                                else {
                                    return;
                                };
                                this.activity_calendar.dragging = true;
                                this.activity_calendar.cursor = None;
                                this.select_activity_day(day, event.modifiers.shift, cx);
                                this.notify_sidebar(cx);
                            }),
                        )
                        .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                            let calendar = &mut this.activity_calendar;
                            // A release outside the grid is noticed here.
                            calendar.dragging &= event.dragging();
                            let day = calendar.day_at(event.position);
                            if calendar.hovered == day {
                                return;
                            }
                            calendar.hovered = day;
                            if calendar.dragging
                                && let Some(day) = day
                            {
                                this.select_activity_day(day, true, cx);
                            }
                            this.notify_sidebar(cx);
                        }))
                        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                            if !hovered && this.activity_calendar.hovered.take().is_some() {
                                this.notify_sidebar(cx);
                            }
                        }))
                        .child(days),
                ),
            )
    }
}

/// The columns that carry a month name: each month's first full column, plus
/// the leading partial month when its name would not touch the next one.
fn month_columns(first: NaiveDate, today: NaiveDate) -> Vec<(u64, String)> {
    let mut columns = Vec::new();
    let mut month = first.with_day(1).expect("every month has a first day");
    while month <= today {
        let week = if month <= first {
            0
        } else {
            (month - first).num_days() as u64 / 7
        };
        if week >= WEEKS {
            break;
        }
        if columns
            .last()
            .is_some_and(|(previous, _)| week - previous < 3)
        {
            columns.pop();
        }
        columns.push((week, month_label(month)));
        month = month + Months::new(1);
    }
    columns
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn east(hours: i32) -> FixedOffset {
        FixedOffset::east_opt(hours * 3600).unwrap()
    }

    fn at(timezone: &FixedOffset, date: NaiveDate, hour: u32) -> i64 {
        timezone
            .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
            .unwrap()
            .timestamp()
    }

    fn session(last_active: i64) -> AgentSession {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.created_at = last_active as u64;
        session.last_reply_at = Some(last_active as u64);
        session
    }

    fn calendar(today: NaiveDate) -> ActivityCalendar {
        ActivityCalendar {
            open: true,
            load: LoadState::Ready,
            today,
            last_week: monday(today),
            ..Default::default()
        }
    }

    #[test]
    fn prompts_count_toward_the_local_day() {
        let id = Uuid::new_v4();
        let zone = east(8);
        let activity = [
            (at(&zone, day(2026, 12, 6), 23), 2),
            (at(&zone, day(2026, 12, 7), 0), 1),
            (at(&zone, day(2026, 12, 7), 9), 4),
        ]
        .map(|(at, prompts)| PromptActivity {
            session_id: id,
            at,
            prompts,
        });
        assert_eq!(
            session_days(&activity, &zone)[&id],
            [(day(2026, 12, 6), 2), (day(2026, 12, 7), 5)]
        );
        // The same instants all fall on the 6th further west.
        assert_eq!(
            session_days(&activity[..2], &east(0))[&id],
            [(day(2026, 12, 6), 3)]
        );
    }

    #[test]
    fn a_range_keeps_sessions_active_on_any_of_its_days() {
        let zone = east(8);
        let today = day(2026, 12, 23);
        // Prompted on the 2nd, then continued on the 20th.
        let continued = session(at(&zone, day(2026, 12, 20), 9));
        // Known only by its recency: its prompts are not in the counts yet.
        let fresh = session(at(&zone, day(2026, 12, 3), 23));
        let later = session(at(&zone, day(2026, 12, 4), 0));
        let mut calendar = calendar(today);
        calendar.sessions = HashMap::from([
            (
                continued.id,
                vec![(day(2026, 12, 2), 3), (day(2026, 12, 20), 5)],
            ),
            (later.id, vec![(day(2026, 12, 4), 1)]),
        ]);

        let all = vec![&continued, &fresh, &later];
        let mut members = all.clone();
        calendar.apply(&mut members);
        assert_eq!(members.len(), 3, "no filter keeps every session");

        let range = DayRange::between(day(2026, 12, 3), day(2026, 12, 1));
        calendar.filter = Some(DateFilter::new(range, &zone));
        let mut members = all;
        calendar.apply(&mut members);
        let ids: Vec<_> = members.iter().map(|session| session.id).collect();
        assert_eq!(ids, [continued.id, fresh.id]);

        let totals = calendar.totals.borrow();
        assert_eq!(
            totals.selected,
            Total {
                prompts: 3,
                sessions: 2
            }
        );
        // The heatmap itself still shows the days outside the range.
        assert_eq!(totals.day(day(2026, 12, 20)).prompts, 5);
        assert_eq!(totals.oldest, Some(day(2026, 12, 2)));
    }

    #[test]
    fn shades_follow_quartiles_instead_of_the_busiest_day() {
        let mut calendar = calendar(day(2026, 12, 23));
        let task = session(0);
        calendar.sessions.insert(
            task.id,
            [2, 4, 6, 8, 900]
                .into_iter()
                .zip(1..)
                .map(|(prompts, date)| (day(2026, 12, date), prompts))
                .collect(),
        );
        calendar.apply(&mut vec![&task]);
        let totals = calendar.totals.borrow();
        let shades: Vec<_> = (1..=6)
            .map(|date| totals.shade(day(2026, 12, date)))
            .collect();
        assert_eq!(shades, [1, 1, 2, 3, 4, 0]);
    }

    #[test]
    fn grid_positions_map_to_days_and_stop_at_today() {
        // A Wednesday, in the last column's third row.
        let calendar = calendar(day(2026, 12, 23));
        calendar.grid.set(Bounds::new(
            point(px(100.0), px(50.0)),
            gpui::size(px(GRID_WIDTH), px(GRID_HEIGHT)),
        ));
        let hit = |week: u64, row: u64| {
            calendar.day_at(point(
                px(100.0 + (week as f32 + 0.5) * DAY_PITCH),
                px(50.0 + (row as f32 + 0.5) * DAY_PITCH),
            ))
        };
        assert_eq!(hit(0, 0), Some(calendar.first_day()));
        assert_eq!(hit(WEEKS - 1, 2), Some(day(2026, 12, 23)));
        assert_eq!(hit(WEEKS - 1, 3), None);
        assert_eq!(hit(WEEKS - 2, 6), Some(day(2026, 12, 20)));
        assert_eq!(calendar.day_at(point(px(10.0), px(60.0))), None);
    }

    #[test]
    fn the_keyboard_cursor_stays_within_history_and_in_view() {
        let today = day(2026, 12, 23);
        let mut calendar = calendar(today);
        assert_eq!(calendar.moved_cursor("a"), None);
        assert_eq!(calendar.moved_cursor("left"), Some(today));
        calendar.cursor = Some(today);
        assert_eq!(calendar.moved_cursor("left"), Some(day(2026, 12, 16)));
        assert_eq!(calendar.moved_cursor("up"), Some(day(2026, 12, 22)));
        assert_eq!(calendar.moved_cursor("home"), Some(day(2026, 12, 21)));
        for key in ["right", "down", "end"] {
            assert_eq!(calendar.moved_cursor(key), Some(today));
        }

        let before = calendar.first_day() - Days::new(1);
        calendar.reveal(before);
        assert_eq!(calendar.first_day(), monday(before));
        calendar.reveal(today);
        assert_eq!(calendar.last_week, monday(today));
    }

    #[test]
    fn paging_stops_at_the_first_activity_and_at_today() {
        let mut calendar = calendar(day(2026, 12, 23));
        assert!(!calendar.can_page_back() && !calendar.can_page_forward());
        let task = session(0);
        let oldest = calendar.first_day() - Days::new(7);
        calendar.sessions.insert(task.id, vec![(oldest, 1)]);
        calendar.apply(&mut vec![&task]);
        calendar.page(true);
        assert!(calendar.first_day() <= oldest);
        assert!(!calendar.can_page_back());
        calendar.page(false);
        assert_eq!(calendar.last_week, monday(calendar.today));
    }

    #[test]
    fn month_names_never_crowd_each_other() {
        for offset in 0..60 {
            let today = day(2026, 12, 23) - Days::new(offset * 7);
            let first = monday(today) - Days::new((WEEKS - 1) * 7);
            let columns = month_columns(first, today);
            assert!((6..=7).contains(&columns.len()), "{columns:?}");
            assert!(columns.windows(2).all(|pair| pair[1].0 - pair[0].0 >= 3));
        }
    }
}
