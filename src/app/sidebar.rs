use chrono::{Datelike, NaiveDate, TimeZone};
use gpui::{AvailableSpace, ContentMask, KeyBinding, actions, size};

use super::run_progress::{PAGE_BOX_WIDTH, RunProgressPlace};
use super::*;
use crate::ui::ActivationExt as _;

actions!(raku_sidebar, [CancelSessionRename]);

/// Move through sessions in their displayed sidebar order.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = raku_sidebar, no_json)]
pub(super) struct SelectAdjacentSidebarSession {
    forward: bool,
}

pub(super) fn bind_window_drag_region<T: 'static>(
    region: Stateful<Div>,
    cx: &mut Context<T>,
    armed: impl Fn(&mut T) -> &mut bool + Copy + 'static,
) -> Stateful<Div> {
    region
        .on_click(|event, window, _| {
            if event.click_count() == 2 {
                crate::platform::titlebar_double_click(window);
            }
        })
        .on_mouse_down_out(cx.listener(move |this, _, _, _| {
            *armed(this) = false;
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, _| {
                *armed(this) = true;
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |this, _, _, _| {
                *armed(this) = false;
            }),
        )
        .on_mouse_move(cx.listener(move |this, _, window, _| {
            if *armed(this) {
                *armed(this) = false;
                crate::platform::start_window_move(window);
            }
        }))
}

const SESSION_RENAME_PARENT_CONTEXT: &str = "SessionRename";
const SESSION_RENAME_FIELD_CONTEXT: &str = "SessionRename > TextInput";

/// Bind sidebar navigation and keep Escape inside the inline rename editor.
/// Initialize after `crate::input::init` so Option-arrows override paragraph
/// motion in text fields inside the Raku window.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            "escape",
            CancelSessionRename,
            Some(SESSION_RENAME_FIELD_CONTEXT),
        ),
        KeyBinding::new(
            "alt-up",
            SelectAdjacentSidebarSession { forward: false },
            Some("Raku"),
        ),
        KeyBinding::new(
            "alt-down",
            SelectAdjacentSidebarSession { forward: true },
            Some("Raku"),
        ),
        KeyBinding::new(
            "alt-up",
            SelectAdjacentSidebarSession { forward: false },
            Some("Raku > TextInput"),
        ),
        KeyBinding::new(
            "alt-down",
            SelectAdjacentSidebarSession { forward: true },
            Some("Raku > TextInput"),
        ),
    ]);
}

/// Height of a session card plus the separation reserved beneath it in the
/// virtualized sidebar list. Keep the gap inside the list row so measured and
/// estimated heights stay identical for off-screen sessions.
const SIDEBAR_SESSION_CARD_HEIGHT: f32 = 32.0;
/// The remove button's hit area: larger than its 13px glyph.
const SIDEBAR_SESSION_REMOVE_SIZE: f32 = 24.0;
const SIDEBAR_SESSION_ROW_GAP: f32 = 1.0;
const SIDEBAR_SESSION_ROW_HEIGHT: f32 = SIDEBAR_SESSION_CARD_HEIGHT + SIDEBAR_SESSION_ROW_GAP;
const TITLEBAR_HEIGHT: f32 = 48.0;
pub(super) const TITLEBAR_BUTTON_SIZE: f32 = 26.0;
// The wider panel glyphs at 21 px cover about the same area as the 20 px list icon.
const PANEL_TOGGLE_ICON_SIZE: f32 = 21.0;
const WINDOW_NAVIGATION_WIDTH: f32 = TRAFFIC_LIGHT_CLEARANCE + TITLEBAR_BUTTON_SIZE;
const TITLEBAR_NAVIGATION_GAP: f32 = 6.0;

/// Follow the session column until the title reaches the fixed window controls.
fn session_title_inset(navigation_width: f32, projects_width: f32) -> f32 {
    (navigation_width + TITLEBAR_NAVIGATION_GAP - projects_width).max(10.0)
}

/// Recent sessions are grouped by day: today and the six days before it, so
/// no weekday name repeats.
const SIDEBAR_HISTORY_DAYS: u64 = 7;
/// How many calendar weeks before those days get their own heading. Older
/// sessions share one "Earlier" group; ten years keeps that a practical
/// non-case.
const SIDEBAR_HISTORY_WEEKS: u64 = 522;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SidebarDateGroup {
    Today,
    Yesterday,
    /// One of the five days before yesterday.
    Weekday(chrono::Weekday),
    /// The days of an older calendar week, which starts on Monday. The newest
    /// one ends where the daily groups begin.
    Week {
        first: NaiveDate,
        last: NaiveDate,
        /// The week ended in an earlier year than today's.
        past_year: bool,
    },
    Earlier,
}

impl SidebarDateGroup {
    fn label(self) -> String {
        match self {
            Self::Today => tr!("sidebar.today"),
            Self::Yesterday => tr!("sidebar.yesterday"),
            Self::Weekday(day) => {
                automations::automation_weekday_label(day.num_days_from_monday() as u8)
            }
            Self::Week {
                first,
                last,
                past_year,
            } => format_sidebar_week(
                first,
                last,
                past_year,
                crate::i18n::uses_east_asian_date_format(),
            ),
            Self::Earlier => tr!("sidebar.more"),
        }
    }
}

/// "Nov 16 – 22", naming the second month or the year only when needed.
fn format_sidebar_week(
    first: NaiveDate,
    last: NaiveDate,
    with_year: bool,
    east_asian: bool,
) -> String {
    let same_month = (first.year(), first.month()) == (last.year(), last.month());
    // A week across New Year needs both years once it needs any.
    let both_years = with_year && first.year() != last.year();
    if east_asian {
        let day = |date: NaiveDate, year: bool| {
            let year = if year {
                format!("{}年", date.year())
            } else {
                String::new()
            };
            format!("{year}{}月{}日", date.month(), date.day())
        };
        return if first == last {
            day(first, with_year)
        } else if same_month {
            format!("{} – {}日", day(first, with_year), last.day())
        } else {
            format!("{} – {}", day(first, with_year), day(last, both_years))
        };
    }
    let start = first.format(if both_years { "%b %-d, %Y" } else { "%b %-d" });
    let end = if first == last {
        String::new()
    } else if same_month {
        format!(" – {}", last.day())
    } else {
        format!(" – {}", last.format("%b %-d"))
    };
    let year = if with_year {
        format!(", {}", last.year())
    } else {
        String::new()
    };
    format!("{start}{end}{year}")
}

/// First instant of a local date, in Unix seconds.
pub(super) fn local_day_start<Tz: TimeZone>(timezone: &Tz, date: NaiveDate) -> i64 {
    let midnight = date.and_hms_opt(0, 0, 0).unwrap();
    // Some timezones skip or repeat midnight. Use the first valid instant of
    // the date, including a skipped day at a dateline move.
    (0..=24 * 60)
        .find_map(|minute| {
            timezone
                .from_local_datetime(&(midnight + chrono::Duration::minutes(minute)))
                .earliest()
        })
        .expect("local date has a valid boundary")
        .timestamp()
}

/// Resolve calendar boundaries off-thread: local timezone lookup can read the
/// filesystem. Frames and row builders only compare these cached Unix seconds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SidebarDateBoundaries {
    /// Each group with the local midnight it starts at, newest first. Resolved
    /// one by one so a daylight-saving change between them stays exact.
    groups: std::sync::Arc<[(i64, SidebarDateGroup)]>,
    tomorrow: i64,
}

impl SidebarDateBoundaries {
    fn at<Tz: TimeZone>(now: DateTime<Tz>) -> Self {
        let today = now.date_naive();
        let timezone = now.timezone();
        let start = |date: NaiveDate| local_day_start(&timezone, date);
        let days = (0..SIDEBAR_HISTORY_DAYS).map(|ago| {
            let date = today - chrono::Days::new(ago);
            let group = match ago {
                0 => SidebarDateGroup::Today,
                1 => SidebarDateGroup::Yesterday,
                _ => SidebarDateGroup::Weekday(date.weekday()),
            };
            (date, group)
        });
        let newest = today - chrono::Days::new(SIDEBAR_HISTORY_DAYS);
        let monday = newest - chrono::Days::new(newest.weekday().num_days_from_monday().into());
        let weeks = (0..SIDEBAR_HISTORY_WEEKS).map(|week| {
            let first = monday - chrono::Days::new(week * 7);
            let last = newest.min(first + chrono::Days::new(6));
            let past_year = last.year() != today.year();
            (
                first,
                SidebarDateGroup::Week {
                    first,
                    last,
                    past_year,
                },
            )
        });
        Self {
            groups: days
                .chain(weeks)
                .map(|(date, group)| (start(date), group))
                .collect(),
            tomorrow: start(today + chrono::Days::new(1)),
        }
    }

    fn group(&self, timestamp: u64) -> SidebarDateGroup {
        let timestamp = i64::try_from(timestamp).unwrap_or(i64::MAX);
        // Starts descend, so this is the first group the timestamp falls in.
        let index = self.groups.partition_point(|(start, _)| timestamp < *start);
        self.groups
            .get(index)
            .map_or(SidebarDateGroup::Earlier, |(_, group)| *group)
    }
}

/// Recency for sidebar ordering. Creation promotes a new fork even when its
/// copied turns are older. Submitting a turn promotes the task immediately;
/// metadata edits such as a rename do not.
pub(super) fn sidebar_session_timestamp(session: &AgentSession) -> u64 {
    session.last_reply_at.unwrap_or(0).max(session.created_at)
}

fn sidebar_session_status_fingerprint(
    status: SessionStatus,
    compacting: bool,
    waiting_on_subagent: bool,
) -> u64 {
    status as u64 * 4 + u64::from(compacting) * 2 + u64::from(waiting_on_subagent)
}

fn sort_sidebar_sessions(sessions: &mut Vec<&AgentSession>, ordering: SidebarOrdering) {
    sessions.sort_by_key(|session| (sidebar_session_timestamp(session), session.created_at));
    if ordering == SidebarOrdering::Newest {
        // Sessions are appended to the store, so reverse timestamp ties too.
        sessions.reverse();
    }
}

/// A project history or a cross-project view.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum SidebarProjectFilter {
    /// Every non-automation task, with and without a project, minus removed projects.
    All,
    /// Starred tasks across all visible workspaces.
    Favorites,
    /// Standalone scheduled automations, isolated from regular histories.
    Automations,
    Project(Uuid),
    /// Projectless tasks have separate workspaces but share one history.
    NoProject,
}

impl SidebarProjectFilter {
    pub(super) fn is_cross_project_history(self) -> bool {
        matches!(self, Self::All | Self::Favorites)
    }

    /// Whether the rows say which project they belong to.
    pub(super) fn names_projects(self) -> bool {
        self.is_cross_project_history() || self == Self::Automations
    }

    /// Whether the list is browsed by date, with week headings and the
    /// activity calendar. Favorites and Scheduled are short curated lists:
    /// their rows are plain, and dates selected elsewhere do not narrow them.
    pub(super) fn is_timeline(self) -> bool {
        !matches!(self, Self::Favorites | Self::Automations)
    }
}

#[cfg(test)]
fn selected_sidebar_sessions<'a>(
    sessions: &'a [AgentSession],
    projects: &[Project],
    removed_project_ids: &HashSet<Uuid>,
    filter: SidebarProjectFilter,
    projectless_root: Option<&Path>,
    ordering: SidebarOrdering,
) -> Vec<&'a AgentSession> {
    let (_, mut sessions) = project_list::project_snapshot(
        sessions,
        projects,
        removed_project_ids,
        &HashSet::new(),
        projectless_root,
        filter,
        &HashSet::new(),
        &Default::default(),
        ProjectSortBy::default(),
        ProjectSortDirection::default(),
    );
    sort_sidebar_sessions(&mut sessions, ordering);
    sessions
}

/// Same classification as `Project::is_projectless`, against a root resolved
/// once per pass. Pre-rename `~/.waku/projects` workspaces count too, so a
/// task in one is never hidden as a removed ordinary project.
pub(super) fn sidebar_project_is_projectless(
    project: &Project,
    projectless_root: Option<&Path>,
) -> bool {
    projectless_root
        .is_some_and(|root| raku_protocol::projectless::is_projectless_path_in(&project.path, root))
}

/// Compact "how long ago" for the sidebar: "just now", then one coarse unit —
/// "5m", "3h", "420d". Days are the largest unit so a glance still reads as a
/// count rather than a date.
pub(super) fn format_time_ago(seconds: u64) -> String {
    match seconds {
        0..=59 => tr!("sidebar.just_now"),
        60..=3_599 => tr!("sidebar.minutes_ago", count = seconds / 60),
        3_600..=86_399 => tr!("sidebar.hours_ago", count = seconds / 3_600),
        _ => tr!("sidebar.days_ago", count = seconds / 86_400),
    }
}

/// A context menu can outlive the task it was opened for.
pub(super) fn toggle_listed_session(
    sessions: &[AgentSession],
    ids: &mut HashSet<Uuid>,
    session_id: Uuid,
) -> bool {
    if !sessions
        .iter()
        .any(|session| session.id == session_id && session.is_listed_task())
    {
        return false;
    }
    if !ids.remove(&session_id) {
        ids.insert(session_id);
    }
    true
}

/// One row of the virtualized sidebar session history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SidebarRow {
    /// Non-interactive heading for sessions kept above the date groups.
    PinnedHeader,
    /// Non-interactive calendar heading for the following sessions.
    DateHeader(SidebarDateGroup),
    /// A started session.
    Session(Uuid),
}

impl SidebarRow {
    fn is_section_header(self) -> bool {
        matches!(self, Self::PinnedHeader | Self::DateHeader(_))
    }

    fn section_label(self) -> Option<String> {
        match self {
            Self::PinnedHeader => Some(tr!("sidebar.pinned")),
            Self::DateHeader(group) => Some(group.label()),
            Self::Session(_) => None,
        }
    }
}

fn grouped_sidebar_rows(
    sessions: &[&AgentSession],
    dates: Option<&SidebarDateBoundaries>,
    pinned_session_ids: &HashSet<Uuid>,
) -> Vec<SidebarRow> {
    let mut rows = Vec::with_capacity(sessions.len() + 7);
    for session in sessions {
        if pinned_session_ids.contains(&session.id) {
            if rows.is_empty() {
                rows.push(SidebarRow::PinnedHeader);
            }
            rows.push(SidebarRow::Session(session.id));
        }
    }
    let mut previous_group = None;
    for session in sessions {
        if pinned_session_ids.contains(&session.id) {
            continue;
        }
        if let Some(dates) = dates {
            let group = dates.group(sidebar_session_timestamp(session));
            if previous_group != Some(group) {
                rows.push(SidebarRow::DateHeader(group));
                previous_group = Some(group);
            }
        }
        rows.push(SidebarRow::Session(session.id));
    }
    rows
}

/// Rows without headings. Pinned sessions still come first.
fn plain_sidebar_rows(
    sessions: &[&AgentSession],
    pinned_session_ids: &HashSet<Uuid>,
) -> Vec<SidebarRow> {
    let (pinned, others): (Vec<_>, Vec<_>) = sessions
        .iter()
        .map(|session| session.id)
        .partition(|id| pinned_session_ids.contains(id));
    pinned
        .into_iter()
        .chain(others)
        .map(SidebarRow::Session)
        .collect()
}

fn sidebar_session_row_index(rows: &[SidebarRow], session_id: Uuid) -> Option<usize> {
    rows.iter()
        .position(|row| *row == SidebarRow::Session(session_id))
}

/// Skip headings and stop at the list edges. A draft or missing selection
/// enters the history at the first or last session, depending on direction.
fn adjacent_sidebar_session(
    rows: &[SidebarRow],
    selected: Option<Uuid>,
    forward: bool,
) -> Option<Uuid> {
    let selected_index = selected.and_then(|id| sidebar_session_row_index(rows, id));
    let candidates = match (selected_index, forward) {
        (Some(index), true) => &rows[index + 1..],
        (Some(index), false) => &rows[..index],
        (None, _) => rows,
    };
    let mut sessions = candidates.iter().filter_map(|row| match row {
        SidebarRow::Session(id) => Some(*id),
        _ => None,
    });
    if forward {
        sessions.next()
    } else {
        sessions.next_back()
    }
}

fn sidebar_remapped_scroll_offset(
    previous_rows: &[SidebarRow],
    rows: &[SidebarRow],
    previous: ListOffset,
) -> Option<ListOffset> {
    // Staying at the top must also reveal any newly inserted first heading.
    if previous.item_ix == 0 && previous.offset_in_item <= Pixels::ZERO {
        return None;
    }
    // Date headings can appear after startup or disappear at midnight. Keep
    // the same row at the viewport edge, or its next session if a heading went.
    [previous.item_ix, previous.item_ix + 1]
        .into_iter()
        .find_map(|previous_index| {
            let anchor = previous_rows.get(previous_index)?;
            let item_ix = rows.iter().position(|row| row == anchor)?;
            Some(ListOffset {
                item_ix,
                offset_in_item: if previous_index == previous.item_ix {
                    previous.offset_in_item
                } else {
                    Pixels::ZERO
                },
            })
        })
}

/// Extra space above a date heading that follows another group, so the
/// heading reads as the start of a new group rather than a trailing row.
const SIDEBAR_GROUP_GAP: f32 = 8.0;

fn sidebar_row_top_gap(rows: &[SidebarRow], index: usize) -> Pixels {
    match rows[index] {
        SidebarRow::DateHeader(_) if index > 0 => px(SIDEBAR_GROUP_GAP),
        SidebarRow::PinnedHeader | SidebarRow::DateHeader(_) | SidebarRow::Session(_) => {
            Pixels::ZERO
        }
    }
}

/// Fixed per position, so nearest-edge selection reveal and per-row size hints
/// stay exact even for unmeasured gapped date headings.
fn sidebar_row_height(rows: &[SidebarRow], index: usize) -> Pixels {
    px(SIDEBAR_SESSION_ROW_HEIGHT) + sidebar_row_top_gap(rows, index)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SidebarStickyHeader {
    row: SidebarRow,
    top_offset: Pixels,
}

fn sidebar_sticky_header(
    rows: &[SidebarRow],
    scroll_top: ListOffset,
) -> Option<SidebarStickyHeader> {
    if scroll_top.item_ix >= rows.len() {
        return None;
    }
    let sticky_height = px(SIDEBAR_SESSION_ROW_HEIGHT);
    let active_index = if rows[scroll_top.item_ix].is_section_header()
        && scroll_top.offset_in_item > sidebar_row_top_gap(rows, scroll_top.item_ix)
    {
        scroll_top.item_ix
    } else {
        rows[..scroll_top.item_ix]
            .iter()
            .rposition(|row| row.is_section_header())?
    };

    let mut y = -scroll_top.offset_in_item;
    let mut top_offset = Pixels::ZERO;
    for index in scroll_top.item_ix..rows.len() {
        if index > active_index {
            if y >= sticky_height {
                break;
            }
            if rows[index].is_section_header() {
                let body_top = y + sidebar_row_top_gap(rows, index);
                if body_top <= Pixels::ZERO {
                    return None;
                }
                if body_top < sticky_height {
                    top_offset = body_top - sticky_height;
                }
                break;
            }
        }
        y += sidebar_row_height(rows, index);
    }

    Some(SidebarStickyHeader {
        row: rows[active_index],
        top_offset,
    })
}

fn sidebar_sticky_reveal_inset(
    rows: &[SidebarRow],
    index: usize,
    viewport_height: Pixels,
) -> Pixels {
    let end = index.min(rows.len());
    if !rows[..end].iter().any(|row| row.is_section_header()) {
        return Pixels::ZERO;
    }
    px(SIDEBAR_SESSION_ROW_HEIGHT)
        .min((viewport_height - sidebar_row_height(rows, index)).max(Pixels::ZERO))
}

fn sidebar_top_aligned_offset(rows: &[SidebarRow], target: usize, top_inset: Pixels) -> ListOffset {
    let mut remaining = top_inset.max(Pixels::ZERO);
    if remaining == Pixels::ZERO {
        return ListOffset {
            item_ix: target,
            offset_in_item: Pixels::ZERO,
        };
    }
    let mut item_ix = target;
    while item_ix > 0 {
        item_ix -= 1;
        let height = sidebar_row_height(rows, item_ix);
        if height >= remaining {
            return ListOffset {
                item_ix,
                offset_in_item: height - remaining,
            };
        }
        remaining -= height;
    }
    ListOffset {
        item_ix: 0,
        offset_in_item: Pixels::ZERO,
    }
}

fn sidebar_bottom_aligned_offset(
    rows: &[SidebarRow],
    target: usize,
    viewport_height: Pixels,
) -> ListOffset {
    let mut item_ix = target;
    let mut height = sidebar_row_height(rows, target);
    while item_ix > 0 && height < viewport_height {
        item_ix -= 1;
        height += sidebar_row_height(rows, item_ix);
    }
    ListOffset {
        item_ix,
        offset_in_item: (height - viewport_height).max(Pixels::ZERO),
    }
}

fn reveal_sidebar_list_row(list: &ListState, rows: &[SidebarRow], index: usize) {
    let viewport = list.viewport_bounds();
    if viewport.size.height <= Pixels::ZERO {
        return;
    }
    let top_inset = sidebar_sticky_reveal_inset(rows, index, viewport.size.height);
    if let Some(item) = list.bounds_for_item(index) {
        if item.top() >= viewport.top() + top_inset && item.bottom() <= viewport.bottom() {
            return;
        }
        if item.top() < viewport.top() + top_inset {
            list.scroll_to(sidebar_top_aligned_offset(rows, index, top_inset));
        } else {
            list.scroll_to_reveal_item(index);
        }
    } else if index <= list.logical_scroll_top().item_ix {
        list.scroll_to(sidebar_top_aligned_offset(rows, index, top_inset));
    } else {
        // Off-screen rows have not necessarily been measured yet. Their
        // sidebar heights are fixed, so align a lower target to the viewport
        // bottom just like scrollIntoView({ block: "nearest" }).
        list.scroll_to(sidebar_bottom_aligned_offset(
            rows,
            index,
            viewport.size.height,
        ));
    }
}

pub(super) fn process_indicator(
    id: impl Into<gpui::ElementId>,
    count: usize,
    theme: &Theme,
) -> Stateful<Div> {
    let tooltip = if count == 1 {
        tr!("background.sidebar_tooltip_process_one")
    } else {
        tr!("background.sidebar_tooltip_process_many", count = count)
    };
    div()
        .id(id)
        .flex_none()
        .tooltip(Tooltip::text(tooltip))
        .child(icon("icons/terminal-square.svg", 12.0, theme.text_tertiary))
}

fn render_sidebar_section_header(label: String, height: Pixels, text_color: Hsla) -> Div {
    div()
        .w_full()
        .h(height)
        .px(px(8.0))
        // Any group gap goes above the label.
        .pt(px(6.0) + height - px(SIDEBAR_SESSION_ROW_HEIGHT))
        .flex()
        .items_center()
        .text_size(sp(11.5))
        .line_height(sp(16.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(text_color)
        .child(div().min_w_0().truncate().child(label))
}

fn render_sidebar_sticky_header(
    list_state: ListState,
    rows: Rc<Vec<SidebarRow>>,
    background: Hsla,
    text_color: Hsla,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            if bounds.size.width <= Pixels::ZERO || bounds.size.height <= Pixels::ZERO {
                return None;
            }
            let sticky = sidebar_sticky_header(&rows, list_state.logical_scroll_top())?;
            let label = sticky.row.section_label()?;
            let sticky_height = px(SIDEBAR_SESSION_ROW_HEIGHT);
            let mut element = div()
                .w_full()
                .h(sticky_height)
                .px(px(10.0))
                .bg(background)
                .block_mouse_except_scroll()
                .debug_selector(|| "sidebar-sticky-header".into())
                .child(render_sidebar_section_header(
                    label,
                    sticky_height,
                    text_color,
                ))
                .into_any_element();
            element.layout_as_root(
                size(
                    AvailableSpace::Definite(bounds.size.width),
                    AvailableSpace::Definite(sticky_height),
                ),
                window,
                cx,
            );
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                element.prepaint_at(
                    point(bounds.origin.x, bounds.origin.y + sticky.top_offset),
                    window,
                    cx,
                );
            });
            Some(element)
        },
        move |bounds, mut element, window, cx| {
            if let Some(element) = element.as_mut() {
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    element.paint(window, cx);
                });
            }
        },
    )
    .absolute()
    .inset_0()
}

impl Raku {
    pub(super) fn start_sidebar_date_clock(&mut self, cx: &mut Context<Self>) {
        // One task owns all refreshes, so a superseded pass cannot land late.
        self.sidebar_date_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let dates = cx
                    .background_executor()
                    .spawn(async { SidebarDateBoundaries::at(Local::now()) })
                    .await;
                let tomorrow = dates.tomorrow;
                if this
                    .update(cx, |this, cx| {
                        if this.sidebar_date_boundaries.as_ref() != Some(&dates) {
                            this.sidebar_date_boundaries = Some(dates);
                            cx.notify();
                        }
                        // A session leaves a day's list once its recency moves
                        // on, unless the counts already know it was there.
                        if this.activity_calendar.is_filtering() {
                            this.refresh_activity(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
                // Wake at the next day; check at least once a minute for
                // timezone changes, wall-clock adjustments, and system wake.
                // An unchanged calendar never requests a frame.
                let now = i64::try_from(unix_time()).unwrap_or(i64::MAX);
                let delay = tomorrow.saturating_sub(now).clamp(1, 60) as u64;
                cx.background_executor()
                    .timer(Duration::from_secs(delay))
                    .await;
            }
        }));
    }

    pub(super) fn window_drag_region(
        &self,
        region: Stateful<Div>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        bind_window_drag_region(region, cx, |this| &mut this.header_drag_armed)
    }
    // ── Sidebar ────────────────────────────────────────────────────────────

    fn render_fps_counter(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let fps = self.fps_value;
        let dot = if fps == 0 {
            theme.text_ghost
        } else if fps >= 55 {
            theme.success
        } else if fps >= 30 {
            theme.warning
        } else {
            theme.danger
        };
        div()
            .flex_none()
            .h(px(26.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .gap(px(5.0))
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .line_height(sp(0.0))
            .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
            .child(
                div()
                    .text_color(theme.text_tertiary)
                    .font_family(crate::md::render::MONO_FAMILY)
                    .child(SharedString::from(format!("{fps} FPS"))),
            )
    }

    fn render_projects_toggle(&self, visible: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let label = if visible {
            tr!("sidebar.hide_projects")
        } else {
            tr!("sidebar.show_projects")
        };
        div()
            .id("toggle-projects")
            .track_focus(&self.navigation.projects_toggle)
            .tab_index(0)
            .size(px(TITLEBAR_BUTTON_SIZE))
            .flex_none()
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_ring(theme)
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(format!("{label} (⌘B)")))
            .child(icon(
                "icons/ant/panel-left.svg",
                PANEL_TOGGLE_ICON_SIZE,
                theme.text,
            ))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_projects_action(&ToggleProjects, window, cx)
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.toggle_projects_action(&ToggleProjects, window, cx);
                    cx.stop_propagation();
                }
            }))
    }

    /// Keep navigation outside both panel trees so the sidebar's clip and
    /// the main header's moving origin never move or hide these controls.
    pub(super) fn render_window_navigation(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id("window-navigation")
            .absolute()
            .top_0()
            .left_0()
            .w(px(WINDOW_NAVIGATION_WIDTH))
            .h(px(TITLEBAR_HEIGHT))
            .flex()
            .items_center()
            .child(
                self.window_drag_region(
                    div()
                        .id("navigation-traffic-light-drag-region")
                        .w(px(TRAFFIC_LIGHT_CLEARANCE))
                        .h_full()
                        .flex_none(),
                    cx,
                ),
            )
            .child(self.render_projects_toggle(self.projects_target_width(window) > 0., cx))
    }

    fn render_right_panel_visibility_toggle(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let label = if self.right_panel_visible {
            tr!("right_panel.hide")
        } else {
            tr!("right_panel.show")
        };
        let show_replying_dot = !self.right_panel_visible && self.selected_side_chat_is_replying();
        let tooltip = if show_replying_dot {
            format!(
                "{label} (⌘⇧B) · {}",
                tr!("side_chat.popover_tooltip_replying")
            )
        } else {
            format!("{label} (⌘⇧B)")
        };
        div()
            .id("toggle-right-panel")
            .role(gpui::Role::Button)
            .aria_label(tooltip.clone())
            .track_focus(&self.right_panel_toggle_focus)
            .tab_index(0)
            .tab_stop(true)
            .size(px(28.0))
            .relative()
            .flex_none()
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_ring(theme)
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tooltip))
            .child(
                div()
                    .mb(px(1.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(
                        "icons/ant/panel-right.svg",
                        PANEL_TOGGLE_ICON_SIZE,
                        theme.text,
                    )),
            )
            .when(show_replying_dot, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(4.0))
                        .right(px(4.0))
                        .child(pulse_dot(5.0, theme.working())),
                )
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.toggle_right_panel_action(&ToggleRightPanel, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    this.toggle_right_panel_action(&ToggleRightPanel, window, cx);
                    cx.stop_propagation();
                }
            }))
    }

    /// Keep the right-panel toggler outside both panel trees so the right
    /// panel's clip and header moves never hide or shift it.
    pub(super) fn render_right_panel_navigation(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id("right-window-navigation")
            .absolute()
            .top_0()
            .right_0()
            .w(px(right_panel::RIGHT_WINDOW_NAVIGATION_WIDTH))
            .h(px(TITLEBAR_HEIGHT))
            .pr(px(14.0))
            .pb(px(1.0))
            .flex()
            .items_center()
            .justify_end()
            .child(self.render_right_panel_visibility_toggle(cx))
    }

    fn install_sidebar_update(&mut self, cx: &mut Context<Self>) {
        if self.update_status != crate::updater::UpdateStatus::Available {
            return;
        }
        let installed = cx
            .try_global::<crate::updater::UpdaterState>()
            .and_then(|state| state.0.as_ref())
            .is_some_and(|updater| updater.install_available_update());
        if installed {
            self.update_status = crate::updater::UpdateStatus::Updating;
            cx.notify();
        }
    }

    fn render_sidebar_update(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        use crate::updater::UpdateStatus;

        if self.update_status == UpdateStatus::Idle {
            return None;
        }
        let theme = Theme::current(cx);
        let updating = self.update_status == UpdateStatus::Updating;
        let label = if updating {
            tr!("updater.updating")
        } else {
            tr!("updater.update")
        };
        Some(
            div()
                .id("sidebar-install-update")
                .role(gpui::Role::Button)
                .aria_label(label.clone())
                .track_focus(&self.sidebar_update_focus)
                .tab_index(0)
                .size(px(TITLEBAR_BUTTON_SIZE))
                .flex_none()
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_default()
                .focus_ring(theme)
                .when(!updating, |button| {
                    button
                        .hover(|style| style.bg(theme.overlay))
                        .active(|style| style.bg(theme.overlay_strong))
                })
                .tooltip(Tooltip::text(label))
                .child(if updating {
                    motion::spin_slow(icon("icons/loader-circle.svg", 20.0, theme.text))
                } else {
                    icon("icons/download.svg", 20.0, theme.accent).into_any_element()
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.install_sidebar_update(cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                        this.install_sidebar_update(cx);
                    }
                })),
        )
    }

    /// Global views stay selected across matching tasks. Project histories
    /// follow the active workspace.
    pub(super) fn sidebar_project_filter(&self) -> SidebarProjectFilter {
        if let Some(filter) = self.navigation.global {
            return filter;
        }
        if self
            .selected_session()
            .is_some_and(AgentSession::is_automation)
        {
            return SidebarProjectFilter::Automations;
        }
        match self.selected_project() {
            Some(project)
                if !sidebar_project_is_projectless(
                    project,
                    self.navigation.projectless_root.as_deref(),
                ) =>
            {
                SidebarProjectFilter::Project(project.id)
            }
            _ => SidebarProjectFilter::NoProject,
        }
    }

    pub(super) fn viewing_empty_automations(&self) -> bool {
        self.sidebar_project_filter() == SidebarProjectFilter::Automations
            && self
                .selected_session()
                .is_none_or(|session| !session.is_automation())
    }

    pub(super) fn viewing_empty_favorites(&self) -> bool {
        self.sidebar_project_filter() == SidebarProjectFilter::Favorites
            && self
                .selected_session()
                .is_none_or(|session| !self.state.favorite_session_ids.contains(&session.id))
            && self
                .pending_session_activation
                .as_ref()
                .is_none_or(|pending| {
                    !self
                        .state
                        .favorite_session_ids
                        .contains(&pending.session_id)
                })
    }

    pub(super) fn session_list_title(&self) -> String {
        match self.sidebar_project_filter() {
            SidebarProjectFilter::All => tr!("sidebar.all_sessions"),
            SidebarProjectFilter::Favorites => tr!("sidebar.favorites"),
            SidebarProjectFilter::Automations => tr!("automation.title"),
            SidebarProjectFilter::NoProject => tr!("project.no_project_name"),
            SidebarProjectFilter::Project(project_id) => self
                .state
                .projects
                .iter()
                .find(|project| project.id == project_id)
                .map(|project| project.name.clone())
                .unwrap_or_else(|| tr!("sidebar.unknown_project")),
        }
    }

    fn render_session_list_title(&self, cx: &App) -> Div {
        let theme = Theme::current(cx);
        div()
            .flex_1()
            .min_w_0()
            .h(px(30.))
            .flex()
            .items_center()
            .px(px(4.))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(sp(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(self.session_list_title()),
            )
    }

    fn render_sidebar_new_task(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let tooltip = if self.sidebar_project_filter() == SidebarProjectFilter::Automations {
            tr!("automation.new_tooltip", shortcut = "⌘N")
        } else {
            tr!("sidebar.new_task", shortcut = "⌘N")
        };
        div()
            .id("sidebar-new-task")
            .tab_index(0)
            .size(px(TITLEBAR_BUTTON_SIZE))
            .flex_none()
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_ring(theme)
            .hover(|element| element.bg(theme.overlay))
            .active(|element| element.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tooltip))
            .child(icon("icons/compose.svg", 20.0, theme.text))
            // The titlebar drags the window from a mouse-down; a press here
            // must stay a click.
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.new_session_action(&NewSession, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.new_session_action(&NewSession, window, cx);
                    cx.stop_propagation();
                }
            }))
    }

    fn session_list_background(&self, theme: Theme) -> Hsla {
        if self.navigation.slide.width > 0. {
            theme.raised
        } else {
            theme.sidebar
        }
    }

    pub(super) fn render_sidebar(
        &self,
        width: f32,
        rows: Rc<Vec<SidebarRow>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let projects = self.navigation.slide.width;
        let title_inset = session_title_inset(WINDOW_NAVIGATION_WIDTH, projects);
        let empty = rows.is_empty();
        let has_calendar = self.sidebar_project_filter().is_timeline();
        self.sync_sidebar_rows(&rows);
        // Restored selection exists before ListState knows the viewport size.
        // Retry after the first layout so nearest-edge alignment has a height.
        if self.sidebar_list_state.viewport_bounds().size.height <= Pixels::ZERO
            && let Some(session_id) = self
                .pending_session_activation
                .as_ref()
                .map(|pending| pending.session_id)
                .or(self.state.selected_session)
        {
            let entity = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = entity.update(cx, |this, cx| {
                    let selected_session = this
                        .pending_session_activation
                        .as_ref()
                        .map(|pending| pending.session_id)
                        .or(this.state.selected_session);
                    if selected_session == Some(session_id) {
                        this.reveal_sidebar_session(session_id);
                        cx.notify();
                    }
                });
            });
        }
        // Reserve the divider inside the header, just like the conversation
        // header. Scrolling only changes its color, never the row geometry.
        let divider = if self.sidebar_list_state.scroll_px_offset_for_scrollbar().y < px(-0.5) {
            theme.border
        } else {
            gpui::transparent_black()
        };
        let background = self.session_list_background(theme);
        let sticky_rows = rows.clone();
        let entity = cx.entity().downgrade();

        div()
            .w(px(width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(background)
            .child(
                self.window_drag_region(
                    div()
                        .id("sidebar-titlebar-drag-region")
                        .h(px(TITLEBAR_HEIGHT))
                        .border_b_1()
                        .border_color(divider)
                        .flex_none()
                        .pl(px(title_inset))
                        .pr(px(10.0))
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(TITLEBAR_NAVIGATION_GAP))
                        .tab_index(0)
                        .tab_group()
                        .tab_stop(false)
                        .child(self.render_session_list_title(cx))
                        .children(self.render_sidebar_update(cx))
                        // Without the Projects column the window controls
                        // take this space, so the button joins Search below.
                        .when(has_calendar && projects > 0., |header| {
                            header.child(self.render_activity_calendar(MenuAlign::BelowLeft, cx))
                        })
                        .child(self.render_sidebar_new_task(cx)),
                    cx,
                ),
            )
            .when(has_calendar, |sidebar| {
                sidebar.children(self.render_activity_filter(cx))
            })
            .when(empty, |sidebar| {
                let empty_label = match self.sidebar_project_filter() {
                    _ if has_calendar && self.activity_calendar.is_filtering() => {
                        tr!("activity_calendar.no_sessions")
                    }
                    SidebarProjectFilter::Automations => tr!("automation.sidebar_empty"),
                    SidebarProjectFilter::Favorites => tr!("sidebar.no_favorites"),
                    _ => tr!("sidebar.empty_sessions"),
                };
                sidebar.child(
                    div()
                        .mt(px(22.))
                        .px(px(14.))
                        .text_center()
                        .text_size(sp(13.))
                        .text_color(theme.text_secondary)
                        .child(empty_label),
                )
            })
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .overflow_hidden()
                    .child(
                        div().px(px(10.0)).size_full().child(bounce(
                            &self.sidebar_list_state,
                            &self.sidebar_scrollbar,
                            list(self.sidebar_list_state.clone(), move |index, window, cx| {
                                entity
                                    .upgrade()
                                    .map(|entity| {
                                        entity.update(cx, |this, cx| {
                                            this.sidebar_row(index, &rows, window, cx)
                                        })
                                    })
                                    .unwrap_or_else(|| div().into_any_element())
                            })
                            .size_full()
                            .pb(px(10.0)),
                        )),
                    )
                    .child(render_sidebar_sticky_header(
                        self.sidebar_list_state.clone(),
                        sticky_rows,
                        background,
                        theme.text_tertiary,
                    ))
                    .child(scrollbar::vertical(
                        &self.sidebar_list_state,
                        &self.sidebar_scrollbar,
                    )),
            )
            .when(projects == 0., |sidebar| {
                sidebar.child(
                    div()
                        .flex_none()
                        .p(px(8.))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(div().flex_1().min_w_0().child(
                            self.sidebar_footer_button(project_list::SidebarAction::Search, cx),
                        ))
                        .when(has_calendar, |footer| {
                            footer.child(self.render_activity_calendar(MenuAlign::AboveLeft, cx))
                        }),
                )
            })
    }

    /// Keep a newly selected task visible without disturbing the sidebar when
    /// its row is already fully inside the viewport.
    pub(super) fn reveal_sidebar_session(&self, session_id: Uuid) {
        let rows = self.sidebar_rows_cached();
        self.sync_sidebar_rows(&rows);
        if let Some(index) = sidebar_session_row_index(&rows, session_id) {
            reveal_sidebar_list_row(&self.sidebar_list_state, &rows, index);
        }
    }

    /// Cache the selected project's grouped history between session, selection,
    /// or local calendar changes. A streaming frame only scans the
    /// allocation-free fingerprint.
    pub(super) fn sidebar_rows_cached(&self) -> Rc<Vec<SidebarRow>> {
        let filter = self.sidebar_project_filter();
        let mut fingerprint = mix(
            0x51de_ba5e_5eed_c0de,
            match filter {
                SidebarProjectFilter::All => 0,
                SidebarProjectFilter::Project(_) => 1,
                SidebarProjectFilter::NoProject => 2,
                SidebarProjectFilter::Automations => 3,
                SidebarProjectFilter::Favorites => 4,
            },
        );
        if let SidebarProjectFilter::Project(project_id) = filter {
            fingerprint = mix_uuid(fingerprint, project_id);
        }
        fingerprint = mix(
            fingerprint,
            match self.state.sidebar_ordering {
                SidebarOrdering::Newest => 1,
                SidebarOrdering::Oldest => 2,
            },
        );
        fingerprint = mix(
            fingerprint,
            match self.state.project_sort_by {
                ProjectSortBy::LastUpdated => 1,
                ProjectSortBy::DateCreated => 2,
                ProjectSortBy::Name => 3,
            },
        );
        fingerprint = mix(
            fingerprint,
            match self.state.project_sort_direction {
                ProjectSortDirection::Descending => 1,
                ProjectSortDirection::Ascending => 2,
            },
        );
        let dates = self.sidebar_date_boundaries.as_ref();
        fingerprint = mix(fingerprint, u64::from(dates.is_some()));
        if let Some(dates) = dates {
            // Every group derives from today and the timezone.
            for (start, _) in [dates.groups.first(), dates.groups.last()]
                .into_iter()
                .flatten()
            {
                fingerprint = mix(fingerprint, *start as u64);
            }
        }
        for session in &self.state.sessions {
            if !session.is_listed_task() {
                if session.is_child() && session.is_busy() {
                    fingerprint = mix_uuid(fingerprint, session.id);
                    if let Some(parent_id) = session.parent_session() {
                        fingerprint = mix_uuid(fingerprint, parent_id);
                    }
                    fingerprint = mix(
                        fingerprint,
                        sidebar_session_status_fingerprint(
                            session.status,
                            session.active_compaction.is_some(),
                            false,
                        ),
                    );
                }
                continue;
            }
            let waiting_on_subagent = session.status == SessionStatus::Working
                && (self.has_blocking_subagent_calls(session.id)
                    || self
                        .background_work
                        .get(&session.id)
                        .is_some_and(|work| work.has_live_foreground_subagent()));
            fingerprint = mix_uuid(fingerprint, session.id);
            fingerprint = mix_uuid(fingerprint, session.project_id);
            fingerprint = mix(fingerprint, sidebar_session_timestamp(session));
            fingerprint = mix(
                fingerprint,
                sidebar_session_status_fingerprint(
                    session.status,
                    session.active_compaction.is_some(),
                    waiting_on_subagent,
                ),
            );
            if let Some(automation) = session.automation.as_ref() {
                fingerprint = mix(fingerprint, 0xA070_4A71);
                fingerprint = mix(fingerprint, u64::from(automation.enabled));
                fingerprint = mix(fingerprint, automation.updated_at);
                fingerprint = mix(fingerprint, automation.consecutive_failures as u64);
                fingerprint = mix(
                    fingerprint,
                    u64::from(self.is_automation_running(session.id)),
                );
            }
        }
        fingerprint = mix(fingerprint, self.activity_calendar.fingerprint());
        fingerprint = mix(fingerprint, self.state.language as u64);
        fingerprint = mix(fingerprint, self.finished_session_ids.len() as u64);
        for id in &self.finished_session_ids {
            fingerprint = mix_uuid(fingerprint, *id);
        }
        for (id, runtime) in &self.runtimes {
            if !runtime.pending_approvals.is_empty() {
                fingerprint = mix_uuid(fingerprint, *id);
            }
        }
        fingerprint = mix(fingerprint, self.live_subagent_parents().count() as u64);
        for id in self.live_subagent_parents() {
            fingerprint = mix_uuid(fingerprint, id);
        }
        fingerprint = mix(fingerprint, self.state.pinned_session_ids.len() as u64);
        for session_id in &self.state.pinned_session_ids {
            fingerprint = mix_uuid(fingerprint, *session_id);
        }
        for project in &self.state.projects {
            fingerprint = mix_uuid(fingerprint, project.id);
            fingerprint = mix(fingerprint, project.created_at);
            for byte in project.name.bytes() {
                fingerprint = mix(fingerprint, byte as u64);
            }
            fingerprint = mix(
                fingerprint,
                u64::from(self.state.removed_project_ids.contains(&project.id)),
            );
            fingerprint = mix(
                fingerprint,
                u64::from(self.state.pinned_project_ids.contains(&project.id)),
            );
        }
        let mut bg_live_count: u64 = 0;
        let mut bg_hash: u64 = 0;
        for (id, work) in &self.background_work {
            let procs = work.live_detached_process_count() as u64;
            let parking = u64::from(work.has_live_parking_work());
            if procs > 0 || parking > 0 {
                bg_live_count += 1;
                let entry = mix(mix(mix_uuid(0, *id), procs), parking);
                bg_hash ^= entry;
            }
        }
        fingerprint = mix(mix(fingerprint, bg_live_count), bg_hash);
        if self.sidebar_rows_fingerprint.get() != Some(fingerprint) {
            *self.sidebar_rows_snapshot.borrow_mut() = Rc::new(self.sidebar_rows());
            self.sidebar_rows_fingerprint.set(Some(fingerprint));
        }
        self.sidebar_rows_snapshot.borrow().clone()
    }

    fn sidebar_rows(&self) -> Vec<SidebarRow> {
        let filter = self.sidebar_project_filter();
        let mut sessions = self.refresh_project_rows(filter);
        sort_sidebar_sessions(&mut sessions, self.state.sidebar_ordering);
        if !filter.is_timeline() {
            return plain_sidebar_rows(&sessions, &self.state.pinned_session_ids);
        }
        self.activity_calendar.apply(&mut sessions);
        grouped_sidebar_rows(
            &sessions,
            self.sidebar_date_boundaries.as_ref(),
            &self.state.pinned_session_ids,
        )
    }

    /// Keep the virtualized list in sync with the current row snapshot.
    /// Rows are cheap values, so only the minimal changed suffix is spliced,
    /// preserving scroll position and measured heights across unrelated churn
    /// (e.g. the active session's `updated_at` bumping on every stream tick).
    fn sync_sidebar_rows(&self, rows: &[SidebarRow]) {
        let filter = Some(self.sidebar_project_filter());
        let previous = self.sidebar_row_project.replace(filter);
        let project_changed = previous != filter;
        let mut cached = self.sidebar_row_cache.borrow_mut();
        if cached.as_slice() == rows && !project_changed {
            return;
        }
        let top = self.sidebar_list_state.logical_scroll_top();
        let anchored_offset = if project_changed {
            self.sidebar_scrollbar.reset();
            let mut offsets = self.navigation.history_offsets.borrow_mut();
            if let Some(previous) = previous {
                offsets.insert(previous, top);
            }
            Some(
                filter
                    .and_then(|key| offsets.remove(&key))
                    .unwrap_or(ListOffset {
                        item_ix: 0,
                        offset_in_item: Pixels::ZERO,
                    }),
            )
        } else {
            sidebar_remapped_scroll_offset(&cached, rows, top)
        };
        let prefix = cached
            .iter()
            .zip(rows.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let old_count = cached.len();
        *cached = rows.to_vec();
        if old_count == 0 {
            self.sidebar_list_state.reset(rows.len());
            self.sidebar_list_state.set_size_hints(
                0..rows.len(),
                (0..rows.len()).map(|index| Some(sidebar_row_height(rows, index))),
            );
        } else {
            self.sidebar_list_state
                .splice(prefix..old_count, rows.len() - prefix);
            // Newly inserted rows have no measured height yet; give them exact
            // row-height hints so the scrollbar keeps a correct total height
            // even across unmeasured gapped date headings.
            self.sidebar_list_state.set_size_hints(
                prefix..rows.len(),
                (prefix..rows.len()).map(|index| Some(sidebar_row_height(rows, index))),
            );
        }
        if let Some(offset) = anchored_offset {
            self.sidebar_list_state.scroll_to(offset);
        }
    }

    fn sidebar_row(
        &self,
        index: usize,
        rows: &[SidebarRow],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match rows.get(index) {
            Some(row @ (SidebarRow::PinnedHeader | SidebarRow::DateHeader(_))) => {
                let label = row.section_label().unwrap_or_default();
                let theme = Theme::current(cx);
                let height = sidebar_row_height(rows, index);
                render_sidebar_section_header(label, height, theme.text_tertiary).into_any_element()
            }
            Some(SidebarRow::Session(session_id)) => {
                self.render_sidebar_session_item(*session_id, window, cx)
            }
            None => div().into_any_element(),
        }
    }

    fn toggle_session_pin(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if !toggle_listed_session(
            &self.state.sessions,
            &mut self.state.pinned_session_ids,
            session_id,
        ) {
            return;
        }
        self.save();
        cx.notify();
    }

    fn toggle_session_favorite(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if !toggle_listed_session(
            &self.state.sessions,
            &mut self.state.favorite_session_ids,
            session_id,
        ) {
            return;
        }
        // Only explicit edits change membership independently of the session
        // catalog. Invalidate once instead of scanning all favorites per frame.
        self.sidebar_rows_fingerprint.set(None);
        let sequence = self.save_status.next_sequence();
        self.write_desktop_documents(sequence);
        cx.notify();
    }

    fn begin_session_rename(
        &mut self,
        session_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(localized_session_title)
        else {
            return;
        };

        self.session_rename = Some(session_id);
        self.session_rename_input.update(cx, |input, cx| {
            input.set_content(title, cx);
            input.select_all_text(cx);
        });
        let focus = self.session_rename_input.read(cx).focus();
        window.on_next_frame(move |window, cx| window.focus(&focus, cx));
        cx.notify();
    }

    pub(super) fn commit_session_rename(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_rename.take() else {
            return;
        };
        let title = self
            .session_rename_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        let should_update = !title.is_empty()
            && self
                .state
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .is_some_and(|session| session.title != title);
        if should_update
            && self
                .state
                .session_mut(session_id)
                .is_some_and(|session| session.set_title(&title))
        {
            self.save();
        }
        cx.notify();
    }

    fn cancel_session_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_rename.take().is_none() {
            return;
        }
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(super) fn select_adjacent_sidebar_session_action(
        &mut self,
        action: &SelectAdjacentSidebarSession,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Repeated presses advance from the highlighted row even while its
        // transcript is still being hydrated in the background.
        let selected = self
            .pending_session_activation
            .as_ref()
            .map(|pending| pending.session_id)
            .or(self.state.selected_session);
        let Some(session_id) =
            adjacent_sidebar_session(&self.sidebar_rows_cached(), selected, action.forward)
        else {
            return;
        };
        self.select_session(session_id, cx);
    }

    /// A native subview can receive the Shift release. Recheck on other input
    /// events so the remove button doesn't stay visible after Shift is released.
    pub(super) fn sync_sidebar_remove_visibility(
        &mut self,
        modifiers: gpui::Modifiers,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let visible = modifiers.shift && window.is_window_active();
        if self.sidebar_session_remove_visible != visible {
            self.sidebar_session_remove_visible = visible;
            cx.notify();
        }
    }

    fn render_sidebar_session_item(
        &self,
        session_id: Uuid,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return div().into_any_element();
        };
        // A subagent or group member waiting for approval is answered from
        // this row's task, so the row says it is waiting; a task waiting on
        // its subagents shows the hourglass.
        let status = self.session_indicator_status(session);
        let selected = sidebar_session_selected(
            self.state.selected_session,
            self.pending_session_activation
                .as_ref()
                .map(|pending| pending.session_id),
            session_id,
        );
        let working = matches!(status, SessionStatus::Connecting | SessionStatus::Working);
        let pinned = self.state.pinned_session_ids.contains(&session_id);
        let favorite = self.state.favorite_session_ids.contains(&session_id);
        let automation_running = self.is_automation_running(session_id);
        let automation_info = session.automation.as_ref().map(|automation| {
            let auto_paused = !automation.enabled
                && automation.consecutive_failures
                    >= crate::model::AUTOMATION_MAX_CONSECUTIVE_FAILURES;
            (
                automation.enabled,
                auto_paused,
                automations::automation_schedule_label(automation.schedule),
            )
        });
        let automation_menu_state = automation_info
            .as_ref()
            .map(|(enabled, ..)| (*enabled, automation_running));
        let finished_indicator = sidebar_session_indicates_finished(
            &self.finished_session_ids,
            selected,
            status,
            session_id,
        );
        let show_automation_indicator = automation_info.is_some()
            && !working
            && !matches!(
                status,
                SessionStatus::Background | SessionStatus::Waiting | SessionStatus::Failed
            );
        // Detached processes and monitors never park a turn (a dev watcher
        // may run forever), so an idle task that still has one running shows
        // a terminal glyph instead of the parked turn's hourglass.
        let running_processes = if matches!(status, SessionStatus::Idle | SessionStatus::Failed) {
            self.session_live_detached_process_count(session_id)
        } else {
            0
        };
        let show_process_indicator = running_processes > 0;
        let rename_input =
            (self.session_rename == Some(session_id)).then(|| self.session_rename_input.clone());
        let renaming = rename_input.is_some();
        let title = if let Some(rename_input) = rename_input {
            div()
                .id(SharedString::from(format!(
                    "session-rename-field-{session_id}"
                )))
                .key_context(SESSION_RENAME_PARENT_CONTEXT)
                .on_action(cx.listener(|this, _: &CancelSessionRename, window, cx| {
                    this.cancel_session_rename(window, cx);
                }))
                .h(px(18.0))
                .flex_1()
                .min_w_0()
                .px(px(4.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(theme.focus_ring())
                .bg(theme.field)
                .flex()
                .items_center()
                .text_size(sp(13.5))
                .text_color(theme.text)
                .child(rename_input)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(sp(13.5))
                .text_color(theme.text)
                .child(SharedString::from(single_line_label(
                    &localized_session_title(session),
                )))
                .into_any_element()
        };
        let group_members = session
            .group_chat
            .as_ref()
            .map(|group| group.active_members().count());
        let raku = cx.entity().downgrade();
        // The sidebar is a cached pane, so the row's open-menu highlight needs
        // a notify on toggle; a window refresh alone keeps the stale frame.
        // Deferred because the keyboard path toggles from inside a listener
        // that already holds this entity.
        let toggled = raku.clone();
        let menu =
            self.menu_handle_with(format!("session-{session_id}"), cx, move |_, window, cx| {
                let toggled = toggled.clone();
                window.defer(cx, move |_, cx| {
                    toggled.update(cx, |_, cx| cx.notify()).ok();
                });
            });
        let row_focus = menu.trigger_focus_handle().clone();
        let keyboard_menu = menu.clone();
        let menu_open = menu.is_open();
        let move_targets = if menu_open && !session.is_automation() {
            self.session_move_targets(session)
        } else {
            Rc::default()
        };
        // Focus changes refresh every cached pane, so reading focus here keeps
        // the hover-revealed controls in step with keyboard focus too.
        let row_focused = row_focus.is_focused(window);
        let row_group = SharedString::from(format!("session-row-{session_id}"));
        // Shift reveals immediate removal on the hovered or focused row.
        let show_remove = self.sidebar_session_remove_visible && !renaming;
        let row = div()
            .id(SharedString::from(format!("session-{}", session.id)))
            .group(row_group.clone())
            .relative()
            .w_full()
            .min_w_0()
            .h(px(SIDEBAR_SESSION_CARD_HEIGHT))
            .flex()
            .items_center()
            .px(px(8.0))
            .rounded(px(7.0))
            .cursor_default()
            // The row keeps its highlight while its context menu is open, so
            // the menu's target stays marked once the pointer moves onto it.
            .when(selected || menu_open, |element| {
                element.bg(theme.sidebar_item_background)
            })
            .when(!selected && !menu_open, |element| {
                element.hover(|element| element.bg(theme.sidebar_item_hover))
            })
            .active(|element| element.bg(theme.sidebar_item_background))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .line_height(sp(18.0))
                    // A group chat leads with its people icon; the tooltip
                    // and the member count keep it from resting on the glyph.
                    .when_some(group_members, |element, count| {
                        element.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(3.0))
                                .text_size(sp(11.5))
                                .text_color(theme.text_tertiary)
                                .child(icon("icons/ant/users.svg", 13.0, theme.text_tertiary))
                                .child(SharedString::from(count.to_string())),
                        )
                    })
                    .child(title)
                    .when(
                        self.navigation
                            .global
                            .is_some_and(SidebarProjectFilter::names_projects)
                            && !renaming,
                        |row| {
                            let name = self
                                .navigation
                                .names
                                .borrow()
                                .get(&session.project_id)
                                .cloned()
                                .unwrap_or_else(|| tr!("project.no_project_name").into());
                            row.child(
                                div()
                                    .max_w(px(72.))
                                    .truncate()
                                    .text_size(sp(11.5))
                                    .text_color(theme.text_secondary)
                                    .child(name),
                            )
                        },
                    )
                    .when(favorite, |element| {
                        element.child(icon("icons/star-filled.svg", 12.0, theme.favorite))
                    })
                    .when(pinned, |element| {
                        element.child(icon("icons/pin.svg", 12.0, theme.text_tertiary))
                    })
                    .when(working, |element| {
                        element.child(motion::spin_slow(icon(
                            "icons/loader-circle-bold.svg",
                            12.0,
                            status_color(&theme, status),
                        )))
                    })
                    .when(status == SessionStatus::Background, |element| {
                        element.child(icon(
                            "icons/hourglass-bold.svg",
                            12.0,
                            status_color(&theme, status),
                        ))
                    })
                    .when(status == SessionStatus::Waiting, |element| {
                        element.child(icon(
                            "icons/alert-bold.svg",
                            12.0,
                            status_color(&theme, status),
                        ))
                    })
                    .when(status == SessionStatus::Failed, |element| {
                        element.child(icon("icons/x-bold.svg", 12.0, status_color(&theme, status)))
                    })
                    .when(show_process_indicator, |element| {
                        element.child(process_indicator(
                            SharedString::from(format!("sidebar-background-process-{session_id}")),
                            running_processes,
                            &theme,
                        ))
                    })
                    .when(show_automation_indicator, |element| {
                        let (enabled, auto_paused, schedule) = automation_info
                            .clone()
                            .expect("checked show_automation_indicator");
                        if automation_running {
                            element.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-automation-running-{session_id}"
                                    )))
                                    .tooltip(Tooltip::text(tr!(
                                        "automation.sidebar_tooltip_running"
                                    )))
                                    .child(motion::spin_slow(icon(
                                        "icons/loader-circle-bold.svg",
                                        12.0,
                                        theme.working(),
                                    ))),
                            )
                        } else if auto_paused {
                            element.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-automation-error-{session_id}"
                                    )))
                                    .tooltip(Tooltip::text(tr!("automation.status_error")))
                                    .child(icon("icons/ant/clock-alert.svg", 12.0, theme.danger)),
                            )
                        } else if !enabled {
                            element.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-automation-paused-{session_id}"
                                    )))
                                    .tooltip(Tooltip::text(tr!("automation.status_paused")))
                                    .child(icon("icons/ant/pause.svg", 12.0, theme.text_ghost)),
                            )
                        } else {
                            let tooltip =
                                tr!("automation.sidebar_tooltip_active", schedule = schedule);
                            element.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-automation-active-{session_id}"
                                    )))
                                    .tooltip(Tooltip::text(tooltip))
                                    .child(icon(
                                        "icons/ant/alarm-clock.svg",
                                        12.0,
                                        theme.text_tertiary,
                                    )),
                            )
                        }
                    })
                    .when(finished_indicator, |element| {
                        element.child(
                            div()
                                .size(px(12.0))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(div().size(px(6.0)).rounded_full().bg(theme.accent)),
                        )
                    }),
            )
            .when(show_remove, |row| {
                row.child(self.render_sidebar_session_remove(
                    session_id,
                    &row_group,
                    selected || menu_open,
                    row_focused,
                    cx,
                ))
            })
            .when(!renaming, |element| {
                element
                    .track_focus(&row_focus)
                    .tab_index(0)
                    .focus_ring(theme)
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        let key = event.keystroke.key.as_str();
                        let modifiers = event.keystroke.modifiers;
                        if matches!(key, "enter" | "space") {
                            this.select_session(session_id, cx);
                            cx.stop_propagation();
                        } else if matches!(key, "backspace" | "delete") && modifiers.platform {
                            this.request_session_removal(session_id, modifiers.shift, window, cx);
                            cx.stop_propagation();
                        } else if key == "f10" && event.keystroke.modifiers.shift {
                            keyboard_menu.open_context_menu(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_session(session_id, cx);
                    }))
            });
        let row = if renaming {
            div()
                .w_full()
                .child(row)
                .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                    if this.session_rename == Some(session_id) {
                        this.commit_session_rename(cx);
                    }
                }))
                .into_any_element()
        } else {
            context_menu(
                div().w_full().child(row),
                SharedString::from(format!("session-menu-{session_id}")),
                &menu,
                move |_| {
                    sidebar_session_menu_items(
                        session_id,
                        pinned,
                        favorite,
                        automation_menu_state,
                        &move_targets,
                        raku.clone(),
                    )
                },
            )
        };

        div()
            .relative()
            .w_full()
            .pb(px(SIDEBAR_SESSION_ROW_GAP))
            .child(row)
            .into_any_element()
    }

    /// The trash button at a session row's trailing edge, rendered only while
    /// Shift is held. It appears on the hovered or keyboard-focused row and
    /// covers the status icons with an opaque copy of the row's own
    /// background, so a long title never shows through. A click removes the
    /// session at once; Shift is the deliberate gesture.
    fn render_sidebar_session_remove(
        &self,
        session_id: Uuid,
        row_group: &SharedString,
        highlighted: bool,
        row_focused: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        // Row backgrounds are translucent over the sidebar, so flatten them
        // onto it: an opaque cover that matches the row exactly.
        let base = self.session_list_background(theme);
        let resting = if highlighted {
            base.blend(theme.sidebar_item_background)
        } else {
            base
        };
        let hovered = if highlighted {
            resting
        } else {
            base.blend(theme.sidebar_item_hover)
        };
        let size = SIDEBAR_SESSION_REMOVE_SIZE;
        div()
            .id(SharedString::from(format!("session-remove-{session_id}")))
            .absolute()
            .top(px((SIDEBAR_SESSION_CARD_HEIGHT - size) / 2.0))
            .right(px(4.0))
            .size(px(size))
            .rounded(px(6.0))
            .bg(resting)
            .group_hover(row_group.clone(), move |style| {
                style.opacity(1.0).bg(hovered)
            })
            .when(!row_focused, |element| element.opacity(0.0))
            .child(
                div()
                    .id("session-remove-glyph")
                    .size_full()
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_default()
                    .hover(|element| element.bg(theme.overlay))
                    .active(|element| element.bg(theme.overlay_strong))
                    .child(icon("icons/trash.svg", 13.0, theme.text_secondary)),
            )
            .tooltip(Tooltip::text(tr!("common.remove")))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.remove_session(session_id, cx);
            }))
    }

    /// Remove a session from the sidebar, asking first unless `immediate`.
    pub(super) fn request_session_removal(
        &mut self,
        session_id: Uuid,
        immediate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if immediate {
            self.remove_session(session_id, cx);
            return;
        }
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return;
        };
        let title = single_line_label(&localized_session_title(session));
        let receiver = window.prompt(
            gpui::PromptLevel::Warning,
            &tr!("session.remove_confirm_title", name = title),
            Some(&tr!("session.remove_confirm_detail")),
            &[
                gpui::PromptButton::cancel(tr!("common.cancel")),
                gpui::PromptButton::new(tr!("common.remove")),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if receiver.await.ok() == Some(1) {
                let _ = this.update(cx, |this, cx| this.remove_session(session_id, cx));
            }
        })
        .detach();
    }

    // ── Header ─────────────────────────────────────────────────────────────

    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let viewing_empty_automations = self.viewing_empty_automations();
        let viewing_empty_favorites = self.viewing_empty_favorites();
        let viewing_empty_global = viewing_empty_automations || viewing_empty_favorites;
        let session = (!viewing_empty_global)
            .then(|| self.selected_session())
            .flatten();
        let title = if viewing_empty_automations {
            tr!("automation.title")
        } else if viewing_empty_favorites {
            tr!("sidebar.favorites")
        } else {
            session
                .map(localized_session_title)
                .unwrap_or_else(|| tr!("session.new_task"))
        };
        div()
            .id("window-header")
            .h(px(TITLEBAR_HEIGHT))
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(8.0))
            // Navigation stays pinned to the window while this header follows
            // the sidebar edge. Reserve only the part still over the header.
            .pl(px((WINDOW_NAVIGATION_WIDTH + 8.0
                - self.sidebar_rendered_width)
                .max(14.0)))
            // Right panel toggler stays pinned to the window's right edge while this
            // header follows the right panel edge. Reserve only the part still over
            // the main header.
            .pr(px((right_panel::RIGHT_WINDOW_NAVIGATION_WIDTH + 8.0
                - self.right_panel_rendered_width)
                .max(14.0)))
            .child(
                self.window_drag_region(
                    div()
                        .id("header-title-drag-region")
                        .h_full()
                        .min_w_0()
                        .flex_shrink(1.0)
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(sp(14.0))
                                .text_color(theme.text)
                                .child(SharedString::from(title)),
                        )
                        .when(!viewing_empty_global, |el| {
                            el.children(self.render_group_edit_button(cx))
                        }),
                    cx,
                ),
            )
            .child(
                self.window_drag_region(
                    div().id("header-center-drag-region").h_full().flex_1(),
                    cx,
                ),
            )
            .when(!viewing_empty_global, |header| {
                header
                    .children(self.render_group_members_trigger(cx))
                    .children(self.render_automation_header_controls(cx))
                    .child(self.render_background_work_summary(cx))
            })
            .when(
                !self.right_panel_visible && self.fps_counter_visible,
                |element| element.child(self.render_fps_counter(cx)),
            )
    }

    // ── Empty states ───────────────────────────────────────────────────────

    /// A scheduled task's prompt on its page, scrolling once it is long. While
    /// the task runs it leaves room for what the run is doing.
    fn render_automation_prompt(
        &self,
        session_id: Uuid,
        prompt: &str,
        running: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        // Kept with those of sent prompts, whose message ids never match.
        let viewport = self
            .user_message_viewports
            .borrow_mut()
            .entry(session_id)
            .or_default()
            .clone();
        let scroll = viewport.scroll_handle.clone();
        // As of the last frame. The probe below asks for another one when this
        // frame finds otherwise, as the first one of a long prompt does.
        let scrolls = scroll.max_offset().y > px(0.5);
        let probe_scroll = scroll.clone();
        let weak = cx.entity().downgrade();
        let focus =
            self.transcript_control_focus(format!("automation-ready-prompt-{session_id}"), cx);
        div()
            .relative()
            .mt(px(14.0))
            .w_full()
            .max_w(px(PAGE_BOX_WIDTH))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.raised)
            .child(
                div()
                    .id("automation-ready-prompt")
                    .w_full()
                    .max_h(px(if running { 160.0 } else { 320.0 }))
                    .p(px(12.0))
                    .rounded(px(9.0))
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .text_size(sp(13.0))
                    .line_height(sp(19.0))
                    .text_color(theme.text_secondary)
                    .when(scrolls, |element| {
                        element
                            .track_focus(&focus)
                            .tab_index(0)
                            .focus_ring(theme)
                            .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
                                if event.keystroke.modifiers.modified() {
                                    return;
                                }
                                let offset = scroll.offset();
                                let max_offset = scroll.max_offset().y;
                                let page = scroll.bounds().size.height * 0.9;
                                let next = match event.keystroke.key.as_str() {
                                    "up" => offset.y + px(40.0),
                                    "down" => offset.y - px(40.0),
                                    "pageup" => offset.y + page,
                                    "pagedown" => offset.y - page,
                                    "home" => Pixels::ZERO,
                                    "end" => -max_offset,
                                    _ => return,
                                };
                                scroll.set_offset(point(
                                    offset.x,
                                    next.clamp(-max_offset, Pixels::ZERO),
                                ));
                                cx.notify();
                                cx.stop_propagation();
                            }))
                    })
                    .child(SharedString::from(prompt.to_owned())),
            )
            .child(
                canvas(
                    move |_, window, cx| {
                        if (probe_scroll.max_offset().y > px(0.5)) != scrolls {
                            window.defer(cx, move |_, cx| {
                                let _ = weak.update(cx, |_, cx| cx.notify());
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_0(),
            )
            .child(
                scrollbar::vertical(&viewport.scroll_handle, &viewport.scrollbar)
                    // Its own full height would reach past the inset.
                    .h_auto()
                    .top(px(8.0))
                    .bottom(px(8.0)),
            )
    }

    pub(super) fn render_empty_state(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        if self.viewing_empty_favorites() {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_8()
                .pb(px(46.0))
                .child(icon("icons/star.svg", 24.0, theme.accent))
                .child(
                    div()
                        .mt(px(16.0))
                        .text_size(sp(20.0))
                        .text_color(theme.text)
                        .child(tr_cow!("sidebar.favorites")),
                )
                .child(
                    div()
                        .mt(px(8.0))
                        .max_w(px(380.0))
                        .text_center()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(19.0))
                        .text_color(theme.text_tertiary)
                        .child(tr_cow!("sidebar.empty_favorites")),
                );
        }
        if self.viewing_empty_automations() {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_8()
                .pb(px(46.0))
                .child(icon("icons/ant/alarm-clock.svg", 24.0, theme.accent))
                .child(
                    div()
                        .mt(px(16.0))
                        .text_size(sp(20.0))
                        .text_color(theme.text)
                        .child(tr_cow!("automation.title")),
                )
                .child(
                    div()
                        .mt(px(8.0))
                        .max_w(px(380.0))
                        .text_center()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(19.0))
                        .text_color(theme.text_tertiary)
                        .child(tr_cow!("automation.empty_description")),
                )
                .child(
                    div()
                        .mt(px(20.0))
                        .id("automation-empty-create")
                        .role(gpui::Role::Button)
                        .track_focus(&self.onboarding_add_project_focus)
                        .tab_index(0)
                        .focus_ring(theme)
                        .h(px(32.0))
                        .px(px(14.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_default()
                        .bg(theme.inverse)
                        .text_color(theme.on_inverse)
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .font_weight(FontWeight::SEMIBOLD)
                        .hover(|element| element.opacity(0.9))
                        .active(|element| element.opacity(0.8))
                        .child(tr_cow!("automation.new_button"))
                        .on_activation(cx, |this, window, cx| {
                            this.open_new_automation_dialog(window, cx);
                        }),
                );
        }
        if let Some(session) = self.selected_session()
            && let Some(automation) = session.automation.as_ref()
        {
            let session_id = session.id;
            let running = self.is_automation_running(session_id);
            let auto_paused = !automation.enabled
                && automation.consecutive_failures
                    >= crate::model::AUTOMATION_MAX_CONSECUTIVE_FAILURES;
            let title = localized_session_title(session);
            let mut meta_parts = vec![
                automations::automation_schedule_label(automation.schedule),
                automations::automation_delivery_label(automation.delivery),
                format!(
                    "{} · {}",
                    automation.provider.short_name(),
                    self.model_display_name(automation.provider, automation.model.as_deref())
                ),
            ];
            if let Some(project) = self.automation_project_name(session) {
                meta_parts.insert(0, project);
            }
            let last_run = automation.last_checked_at.map(|last| {
                tr!(
                    "automation.last_run",
                    time = automations::format_automation_timestamp(last)
                )
            });
            // No result announces a run here, so this leads to its steps.
            let last_run_link = automation
                .recent_runs
                .last()
                .filter(|run| !running && !run.steps.is_empty())
                .zip(last_run.clone())
                .and_then(|(run, label)| self.render_run_link(session_id, label, run, cx));
            if last_run_link.is_none() {
                meta_parts.push(last_run.unwrap_or_else(|| tr!("automation.never_run")));
            }
            if automation.enabled
                && let Some(next) = automation.next_run_at
            {
                meta_parts.push(tr!(
                    "automation.next_run",
                    time = automations::format_automation_timestamp(next)
                ));
            }
            let (status_glyph, status_color) = if running {
                ("icons/loader-circle-bold.svg", theme.working())
            } else if auto_paused {
                ("icons/ant/clock-alert.svg", theme.danger)
            } else if !automation.enabled {
                ("icons/ant/pause.svg", theme.text_tertiary)
            } else {
                ("icons/ant/alarm-clock.svg", theme.accent)
            };
            let run_card = self.render_run_progress(RunProgressPlace::TaskPage, cx);
            let run_focus =
                self.transcript_control_focus(format!("automation-ready-run-{session_id}"), cx);
            let edit_focus =
                self.transcript_control_focus(format!("automation-ready-edit-{session_id}"), cx);
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_8()
                .pb(px(46.0))
                .child(if running {
                    motion::spin_slow(icon(status_glyph, 22.0, status_color))
                } else {
                    icon(status_glyph, 22.0, status_color).into_any_element()
                })
                .child(
                    div()
                        .mt(px(14.0))
                        .max_w(px(520.0))
                        .text_center()
                        .text_size(sp(18.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .mt(px(6.0))
                        .max_w(px(520.0))
                        .text_center()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text_tertiary)
                        .child(SharedString::from(meta_parts.join(" · "))),
                )
                .children(last_run_link.map(|link| div().mt(px(10.0)).child(link)))
                .child(self.render_automation_prompt(session_id, &automation.prompt, running, cx))
                .children(run_card)
                .when_some(
                    automation.last_error.clone().filter(|_| !running),
                    |el, error| {
                        el.child(
                            div()
                                .mt(px(10.0))
                                .max_w(px(PAGE_BOX_WIDTH))
                                .text_center()
                                .text_size(sp(12.0))
                                .text_color(theme.danger)
                                .child(tr!("automation.error_banner", error = error)),
                        )
                    },
                )
                .child(
                    div()
                        .mt(px(18.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("automation-ready-run")
                                .role(gpui::Role::Button)
                                .track_focus(&run_focus)
                                .tab_index(0)
                                .focus_ring(theme)
                                .h(px(30.0))
                                .px(px(14.0))
                                .rounded_full()
                                .bg(if running {
                                    theme.overlay
                                } else {
                                    theme.inverse
                                })
                                .text_color(if running {
                                    theme.text_ghost
                                } else {
                                    theme.on_inverse
                                })
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .cursor_default()
                                .when(!running, |btn| {
                                    btn.hover(|s| s.opacity(0.9))
                                        .active(|s| s.opacity(0.8))
                                        .on_activation(cx, move |this, _, cx| {
                                            this.trigger_automation_now(session_id, cx);
                                        })
                                })
                                .child(SharedString::from(if running {
                                    tr!("automation.header_running")
                                } else {
                                    tr!("automation.run_now")
                                })),
                        )
                        .child(
                            div()
                                .id("automation-ready-edit")
                                .role(gpui::Role::Button)
                                .track_focus(&edit_focus)
                                .tab_index(0)
                                .focus_ring(theme)
                                .h(px(30.0))
                                .px(px(14.0))
                                .rounded_full()
                                .border_1()
                                .border_color(theme.border_strong)
                                .text_color(theme.text)
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .flex()
                                .items_center()
                                .cursor_default()
                                .hover(|s| s.bg(theme.overlay))
                                .active(|s| s.bg(theme.overlay_strong))
                                .on_activation(cx, move |this, window, cx| {
                                    this.open_edit_automation_dialog(session_id, window, cx);
                                })
                                .child(tr_cow!("automation.edit")),
                        ),
                );
        }
        if self.selected_project().is_none() {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_8()
                .pb(px(46.0))
                .child(icon("icons/sparkle.svg", 24.0, theme.accent))
                .child(
                    div()
                        .mt(px(16.0))
                        .text_size(sp(20.0))
                        .text_color(theme.text)
                        .child(tr_cow!("onboarding.open_project_to_begin")),
                )
                .child(
                    div()
                        .mt(px(8.0))
                        .max_w(px(380.0))
                        .text_center()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(19.0))
                        .text_color(theme.text_tertiary)
                        .child(tr_cow!("onboarding.description")),
                )
                .child(
                    div()
                        .mt(px(20.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.0))
                        .tab_index(0)
                        .tab_group()
                        .tab_stop(false)
                        .child(
                            div()
                                .id("onboarding-add-project")
                                .track_focus(&self.onboarding_add_project_focus)
                                .tab_index(0)
                                .focus_ring(theme)
                                .h(px(32.0))
                                .px(px(14.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .cursor_default()
                                .bg(theme.inverse)
                                .text_color(theme.on_inverse)
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .hover(|element| element.opacity(0.9))
                                .active(|element| element.opacity(0.8))
                                .child(tr_cow!("onboarding.open_project_folder"))
                                .on_click(cx.listener(|this, _, _, cx| this.add_project(cx)))
                                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                        this.add_project(cx);
                                        cx.stop_propagation();
                                    }
                                })),
                        )
                        .child(
                            div()
                                .id("onboarding-projectless")
                                .track_focus(&self.onboarding_projectless_focus)
                                .tab_index(1)
                                .focus_ring(theme)
                                .h(px(30.0))
                                .px(px(12.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .cursor_default()
                                .text_color(theme.text_secondary)
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .hover(|element| element.bg(theme.overlay))
                                .active(|element| element.bg(theme.overlay_strong))
                                .child(icon("icons/folder-dashed.svg", 11.0, theme.text_tertiary))
                                .child(tr_cow!("project.no_project"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.create_projectless_session(cx);
                                }))
                                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                        this.create_projectless_session(cx);
                                        cx.stop_propagation();
                                    }
                                })),
                        ),
                );
        }
        let projectless_selected = self.selected_project().is_some_and(Project::is_projectless);
        let project_name = self
            .selected_project()
            .map(|project| {
                if project.is_projectless() {
                    tr!("project.without_a_project")
                } else {
                    project.display_name()
                }
            })
            .unwrap_or_else(|| tr!("project.your_project"));
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_8()
            .pb(px(52.0))
            .child(icon("icons/sparkle.svg", 20.0, theme.accent))
            .child(
                div()
                    .mt(px(14.0))
                    .flex()
                    .items_baseline()
                    .text_size(sp(20.0))
                    .text_color(theme.text)
                    .when(projectless_selected, |element| {
                        element.child(tr_cow!("onboarding.what_should_we_build"))
                    })
                    .when(!projectless_selected, |element| {
                        element
                            .child(tr_cow!("onboarding.what_should_we_build_in"))
                            .child(project_name)
                            .child(tr_cow!("onboarding.question_mark"))
                    }),
            )
    }
}

pub(super) fn localized_session_title(session: &AgentSession) -> String {
    let title = session.display_title();
    if title == AgentSession::DEFAULT_TITLE {
        tr!("session.new_task")
    } else {
        title.to_owned()
    }
}

fn sidebar_session_selected(
    selected_session: Option<Uuid>,
    pending_session: Option<Uuid>,
    session_id: Uuid,
) -> bool {
    pending_session.map_or(selected_session == Some(session_id), |pending| {
        pending == session_id
    })
}

pub(super) fn sidebar_session_indicates_finished(
    finished_session_ids: &HashSet<Uuid>,
    selected: bool,
    status: SessionStatus,
    session_id: Uuid,
) -> bool {
    !selected && status == SessionStatus::Idle && finished_session_ids.contains(&session_id)
}

fn sidebar_session_menu_items(
    session_id: Uuid,
    pinned: bool,
    favorite: bool,
    automation_state: Option<(bool, bool)>,
    move_targets: &Rc<[(Uuid, SharedString)]>,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if let Some((enabled, running)) = automation_state {
        let run_raku = raku.clone();
        let toggle_raku = raku.clone();
        let edit_raku = raku.clone();
        items.push(
            MenuItem::new(tr!("automation.run_now"), move |_, cx| {
                let _ = run_raku.update(cx, |raku, cx| {
                    raku.trigger_automation_now(session_id, cx);
                });
            })
            .disabled(running),
        );
        items.push(MenuItem::new(
            if enabled {
                tr!("automation.pause")
            } else {
                tr!("automation.resume")
            },
            move |_, cx| {
                let _ = toggle_raku.update(cx, |raku, cx| {
                    raku.set_automation_enabled(session_id, !enabled, cx);
                });
            },
        ));
        items.push(MenuItem::new(
            tr!("automation.edit_menu"),
            move |window, cx| {
                let _ = edit_raku.update(cx, |raku, cx| {
                    raku.open_edit_automation_dialog(session_id, window, cx);
                });
            },
        ));
        items.push(MenuItem::Separator);
    }
    let pin_raku = raku.clone();
    let favorite_raku = raku.clone();
    let rename_raku = raku.clone();
    let title_raku = raku.clone();
    let move_raku = raku.clone();
    let copy_raku = raku.clone();
    let export_raku = raku.clone();
    let remove_raku = raku;
    // A scheduled task changes its project in its own dialog.
    let move_item = automation_state.is_none().then(|| {
        let label = tr!("session.move_to_project");
        if move_targets.is_empty() {
            return MenuItem::new(label, |_, _| {}).disabled(true);
        }
        let targets = move_targets.clone();
        MenuItem::submenu(label, move |_| {
            targets
                .iter()
                .map(|(project_id, name)| {
                    let project_id = *project_id;
                    let raku = move_raku.clone();
                    MenuItem::new(name.clone(), move |_, cx| {
                        let _ = raku.update(cx, |raku, cx| {
                            raku.move_session_to_project(session_id, project_id, cx);
                        });
                    })
                })
                .collect()
        })
    });
    items.extend([
        MenuItem::new(tr!("common.rename"), move |window, cx| {
            let _ = rename_raku.update(cx, |raku, cx| {
                raku.begin_session_rename(session_id, window, cx);
            });
        }),
        MenuItem::new(tr!("session.generate_title"), move |_, cx| {
            let _ = title_raku.update(cx, |raku, cx| {
                raku.generate_session_title(session_id, cx);
            });
        }),
        MenuItem::Separator,
        MenuItem::new(
            if pinned {
                tr!("session.unpin")
            } else {
                tr!("session.pin")
            },
            move |_, cx| {
                let _ = pin_raku.update(cx, |raku, cx| raku.toggle_session_pin(session_id, cx));
            },
        ),
        MenuItem::new(
            if favorite {
                tr!("session.remove_favorite")
            } else {
                tr!("session.add_favorite")
            },
            move |_, cx| {
                let _ = favorite_raku
                    .update(cx, |raku, cx| raku.toggle_session_favorite(session_id, cx));
            },
        ),
        MenuItem::Separator,
    ]);
    items.extend(move_item);
    items.extend([
        MenuItem::submenu(tr!("common.copy"), {
            let copy_raku = copy_raku.clone();
            move |_| {
                let copy_conversation_raku = copy_raku.clone();
                let copy_all_raku = copy_raku.clone();
                let copy_deeplink_raku = copy_raku.clone();
                vec![
                    MenuItem::new(tr!("session.copy_conversation"), move |_, cx| {
                        let _ = copy_conversation_raku.update(cx, |raku, cx| {
                            raku.copy_session(
                                session_id,
                                crate::session_export::ExportScope::Conversation,
                                cx,
                            );
                        });
                    }),
                    MenuItem::new(tr!("session.copy_all"), move |_, cx| {
                        let _ = copy_all_raku.update(cx, |raku, cx| {
                            raku.copy_session(
                                session_id,
                                crate::session_export::ExportScope::All,
                                cx,
                            );
                        });
                    }),
                    MenuItem::new(tr!("session.copy_deeplink"), move |_, cx| {
                        let _ = copy_deeplink_raku.update(cx, |raku, cx| {
                            raku.copy_session_deeplink(session_id, cx);
                        });
                    }),
                ]
            }
        }),
        MenuItem::submenu(tr!("common.export"), {
            let export_raku = export_raku.clone();
            move |_| {
                let export_conversation_raku = export_raku.clone();
                let export_all_raku = export_raku.clone();
                vec![
                    MenuItem::new(tr!("session.export_conversation"), move |_, cx| {
                        let _ = export_conversation_raku.update(cx, |raku, cx| {
                            raku.export_session(
                                session_id,
                                crate::session_export::ExportScope::Conversation,
                                cx,
                            );
                        });
                    }),
                    MenuItem::new(tr!("session.export_all"), move |_, cx| {
                        let _ = export_all_raku.update(cx, |raku, cx| {
                            raku.export_session(
                                session_id,
                                crate::session_export::ExportScope::All,
                                cx,
                            );
                        });
                    }),
                ]
            }
        }),
        MenuItem::Separator,
        MenuItem::new(tr!("common.remove"), move |_, cx| {
            let _ = remove_raku.update(cx, |raku, cx| raku.remove_session(session_id, cx));
        })
        .destructive(),
    ]);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_title_clears_window_controls_throughout_the_slide() {
        let controls = 112.;
        assert_eq!(session_title_inset(controls, 180.), 10.);
        for projects in [180., 120., 80., 40., 0.] {
            let inset = session_title_inset(controls, projects);
            assert!(projects + inset >= controls + TITLEBAR_NAVIGATION_GAP);
            // Even with Update and New Task both present the title can
            // truncate in its own slot without moving either button.
            assert!(
                inset + 10. + 2. * (TITLEBAR_BUTTON_SIZE + TITLEBAR_NAVIGATION_GAP)
                    < SIDEBAR_MIN_WIDTH
            );
        }
    }

    #[gpui::test]
    fn sidebar_option_arrows_override_composer_paragraph_motion(cx: &mut gpui::TestAppContext) {
        struct Harness {
            composer: Entity<ComposerInput>,
            received: Vec<bool>,
            composer_context: &'static str,
        }

        impl Render for Harness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .key_context("Raku")
                    .w(px(300.0))
                    .on_action(
                        cx.listener(|this, action: &SelectAdjacentSidebarSession, _, _| {
                            this.received.push(action.forward);
                        }),
                    )
                    .child(
                        div()
                            .key_context(self.composer_context)
                            .child(self.composer.clone()),
                    )
            }
        }

        cx.update(|cx| {
            crate::input::init(cx);
            super::super::autocomplete::init(cx);
            super::super::composer_history::init(cx);
            init(cx);
        });
        let (harness, cx) = cx.add_window_view(|window, cx| Harness {
            composer: cx.new(|cx| ComposerInput::new(window, cx)),
            received: Vec::new(),
            composer_context: "Composer",
        });
        let composer = cx.read_entity(&harness, |harness, _| harness.composer.clone());
        cx.update(|window, cx| window.focus(&composer.read(cx).focus(), cx));
        for composer_context in [
            "Composer",
            "ComposerHistory",
            "ComposerPrediction",
            "ComposerHistory ComposerPrediction",
            "ComposerAutocomplete",
        ] {
            harness.update(cx, |harness, cx| {
                harness.composer_context = composer_context;
                harness.received.clear();
                cx.notify();
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("alt-up alt-down");
            assert_eq!(
                cx.read_entity(&harness, |harness, _| harness.received.clone()),
                [false, true],
                "Option-arrows must navigate sessions in {composer_context}",
            );
        }
    }

    fn calendar_time(year: i32, month: u32, day: u32, hour: u32) -> DateTime<chrono::FixedOffset> {
        chrono::FixedOffset::east_opt(8 * 3_600)
            .unwrap()
            .with_ymd_and_hms(year, month, day, hour, 0, 0)
            .unwrap()
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn week(first: NaiveDate, last: NaiveDate) -> SidebarDateGroup {
        SidebarDateGroup::Week {
            first,
            last,
            past_year: false,
        }
    }

    #[test]
    fn sidebar_groups_recent_days_then_calendar_weeks() {
        use SidebarDateGroup::*;
        use chrono::Weekday::*;

        // A Friday.
        let dates = SidebarDateBoundaries::at(calendar_time(2026, 10, 30, 12));
        for (timestamp, expected) in [
            // A clock ahead of ours.
            (calendar_time(2026, 11, 5, 0), Today),
            (calendar_time(2026, 10, 30, 0), Today),
            (calendar_time(2026, 10, 29, 23), Yesterday),
            (calendar_time(2026, 10, 28, 23), Weekday(Wed)),
            (calendar_time(2026, 10, 24, 0), Weekday(Sat)),
            // The rest of that week, up to the daily groups.
            (
                calendar_time(2026, 10, 23, 23),
                week(date(2026, 10, 19), date(2026, 10, 23)),
            ),
            (
                calendar_time(2026, 10, 18, 23),
                week(date(2026, 10, 12), date(2026, 10, 18)),
            ),
            (
                calendar_time(2026, 1, 4, 23),
                week(date(2025, 12, 29), date(2026, 1, 4)),
            ),
            (
                calendar_time(2025, 12, 28, 23),
                Week {
                    first: date(2025, 12, 22),
                    last: date(2025, 12, 28),
                    past_year: true,
                },
            ),
            (calendar_time(2010, 1, 1, 12), Earlier),
        ] {
            assert_eq!(dates.group(timestamp.timestamp() as u64), expected);
        }

        // Local midnight is still the previous day in UTC.
        let midnight = Utc.with_ymd_and_hms(2026, 10, 29, 16, 0, 0).unwrap();
        assert_eq!(dates.group(midnight.timestamp() as u64), Today);
        assert_eq!(dates.group(midnight.timestamp() as u64 - 1), Yesterday);
    }

    #[test]
    fn sidebar_daily_groups_leave_no_gap_on_any_weekday() {
        for day in 2..=8 {
            let dates = SidebarDateBoundaries::at(calendar_time(2026, 11, day, 12));
            let today = date(2026, 11, day);
            let SidebarDateGroup::Week { first, last, .. } = dates.groups[7].1 else {
                panic!("a week follows the daily groups");
            };
            assert_eq!(last, today - chrono::Days::new(7));
            assert_eq!(first.weekday(), chrono::Weekday::Mon);
            assert!((0..7).contains(&(last - first).num_days()));
            assert!(dates.groups.is_sorted_by(|a, b| a.0 > b.0));
        }
    }

    #[test]
    fn sidebar_week_labels_name_only_what_differs() {
        for (first, last, with_year, english, east_asian) in [
            (
                date(2026, 11, 16),
                date(2026, 11, 22),
                false,
                "Nov 16 – 22",
                "11月16日 – 22日",
            ),
            (
                date(2026, 11, 30),
                date(2026, 12, 6),
                false,
                "Nov 30 – Dec 6",
                "11月30日 – 12月6日",
            ),
            (
                date(2026, 12, 14),
                date(2026, 12, 14),
                false,
                "Dec 14",
                "12月14日",
            ),
            (
                date(2025, 12, 29),
                date(2026, 1, 4),
                false,
                "Dec 29 – Jan 4",
                "12月29日 – 1月4日",
            ),
            (
                date(2025, 11, 17),
                date(2025, 11, 23),
                true,
                "Nov 17 – 23, 2025",
                "2025年11月17日 – 23日",
            ),
            (
                date(2025, 9, 29),
                date(2025, 10, 5),
                true,
                "Sep 29 – Oct 5, 2025",
                "2025年9月29日 – 10月5日",
            ),
            (
                date(2024, 12, 30),
                date(2025, 1, 5),
                true,
                "Dec 30, 2024 – Jan 5, 2025",
                "2024年12月30日 – 2025年1月5日",
            ),
        ] {
            assert_eq!(format_sidebar_week(first, last, with_year, false), english);
            assert_eq!(
                format_sidebar_week(first, last, with_year, true),
                east_asian
            );
        }
    }

    #[test]
    fn sidebar_headers_preserve_both_sort_orders_and_omit_empty_groups() {
        use SidebarDateGroup::*;

        let project_id = Uuid::new_v4();
        let dates = SidebarDateBoundaries::at(calendar_time(2026, 10, 30, 12));
        let sessions = [
            (2026, 10, 30, 10),
            (2026, 10, 30, 9),
            (2026, 10, 20, 12),
            (2010, 1, 1, 12),
        ]
        .map(|(year, month, day, hour)| {
            let mut session = AgentSession::new(project_id, ProviderKind::Codex);
            session.created_at = calendar_time(year, month, day, hour).timestamp() as u64;
            session
        });
        let mut sorted = sessions.iter().collect::<Vec<_>>();
        let unpinned = HashSet::new();
        sort_sidebar_sessions(&mut sorted, SidebarOrdering::Newest);
        let newest = vec![
            SidebarRow::DateHeader(Today),
            SidebarRow::Session(sessions[0].id),
            SidebarRow::Session(sessions[1].id),
            SidebarRow::DateHeader(week(date(2026, 10, 19), date(2026, 10, 23))),
            SidebarRow::Session(sessions[2].id),
            SidebarRow::DateHeader(Earlier),
            SidebarRow::Session(sessions[3].id),
        ];
        assert_eq!(
            grouped_sidebar_rows(&sorted, Some(&dates), &unpinned),
            newest
        );

        sort_sidebar_sessions(&mut sorted, SidebarOrdering::Oldest);
        assert_eq!(
            grouped_sidebar_rows(&sorted, Some(&dates), &unpinned),
            vec![
                SidebarRow::DateHeader(Earlier),
                SidebarRow::Session(sessions[3].id),
                SidebarRow::DateHeader(week(date(2026, 10, 19), date(2026, 10, 23))),
                SidebarRow::Session(sessions[2].id),
                SidebarRow::DateHeader(Today),
                SidebarRow::Session(sessions[1].id),
                SidebarRow::Session(sessions[0].id),
            ]
        );
        assert!(grouped_sidebar_rows(&[], Some(&dates), &unpinned).is_empty());
        assert_eq!(
            grouped_sidebar_rows(&sorted, None, &unpinned),
            sorted
                .iter()
                .map(|session| SidebarRow::Session(session.id))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn sidebar_arrow_navigation_follows_display_order_and_skips_headers() {
        let ids = [9, 2, 12, 1].map(Uuid::from_u128);
        let rows = [
            SidebarRow::PinnedHeader,
            SidebarRow::Session(ids[0]),
            SidebarRow::Session(ids[1]),
            SidebarRow::DateHeader(SidebarDateGroup::Today),
            SidebarRow::Session(ids[2]),
            SidebarRow::DateHeader(SidebarDateGroup::Yesterday),
            SidebarRow::Session(ids[3]),
        ];

        for pair in ids.windows(2) {
            assert_eq!(
                adjacent_sidebar_session(&rows, Some(pair[0]), true),
                Some(pair[1])
            );
            assert_eq!(
                adjacent_sidebar_session(&rows, Some(pair[1]), false),
                Some(pair[0])
            );
        }
        assert_eq!(adjacent_sidebar_session(&rows, Some(ids[0]), false), None);
        assert_eq!(adjacent_sidebar_session(&rows, Some(ids[3]), true), None);
        for selected in [None, Some(Uuid::from_u128(99))] {
            assert_eq!(
                adjacent_sidebar_session(&rows, selected, true),
                Some(ids[0])
            );
            assert_eq!(
                adjacent_sidebar_session(&rows, selected, false),
                Some(ids[3])
            );
        }
    }

    #[test]
    fn sidebar_arrow_navigation_handles_empty_single_and_long_histories() {
        let rows: Vec<_> = (1..=12)
            .map(|id| SidebarRow::Session(Uuid::from_u128(id)))
            .collect();
        assert_eq!(
            adjacent_sidebar_session(&rows, Some(Uuid::from_u128(9)), true),
            Some(Uuid::from_u128(10))
        );
        for forward in [false, true] {
            assert_eq!(adjacent_sidebar_session(&[], None, forward), None);
            assert_eq!(
                adjacent_sidebar_session(&[SidebarRow::PinnedHeader], None, forward),
                None
            );
            assert_eq!(
                adjacent_sidebar_session(&rows[..1], Some(Uuid::from_u128(1)), forward),
                None
            );
        }
    }

    #[test]
    fn sidebar_pins_stay_above_dates_within_the_selected_project() {
        let projects =
            ["first", "second"].map(|name| Project::from_path(Path::new("/work").join(name)));
        let dates = SidebarDateBoundaries::at(calendar_time(2026, 10, 30, 12));
        let sessions = [(0, 30), (0, 20), (0, 13), (1, 30)].map(|(project, day)| {
            let mut session = AgentSession::new(projects[project].id, ProviderKind::Codex);
            session.push_message(MessageRole::User, "Started task");
            session.created_at = calendar_time(2026, 10, day, 10).timestamp() as u64;
            session
        });
        let mut pins = HashSet::from([sessions[0].id, sessions[2].id, sessions[3].id]);
        for (ordering, pinned_order) in [
            (SidebarOrdering::Newest, [0, 2]),
            (SidebarOrdering::Oldest, [2, 0]),
        ] {
            let history = selected_sidebar_sessions(
                &sessions,
                &projects,
                &HashSet::new(),
                SidebarProjectFilter::Project(projects[0].id),
                None,
                ordering,
            );
            assert_eq!(
                grouped_sidebar_rows(&history, Some(&dates), &pins),
                vec![
                    SidebarRow::PinnedHeader,
                    SidebarRow::Session(sessions[pinned_order[0]].id),
                    SidebarRow::Session(sessions[pinned_order[1]].id),
                    SidebarRow::DateHeader(week(date(2026, 10, 19), date(2026, 10, 23))),
                    SidebarRow::Session(sessions[1].id),
                ]
            );
        }

        let history = selected_sidebar_sessions(
            &sessions,
            &projects,
            &HashSet::new(),
            SidebarProjectFilter::Project(projects[0].id),
            None,
            SidebarOrdering::Newest,
        );
        // Pins are visible even before the background calendar lookup lands.
        assert_eq!(
            grouped_sidebar_rows(&history, None, &pins),
            vec![
                SidebarRow::PinnedHeader,
                SidebarRow::Session(sessions[0].id),
                SidebarRow::Session(sessions[2].id),
                SidebarRow::Session(sessions[1].id),
            ]
        );
        // Lists without headings keep the pins first.
        assert_eq!(
            plain_sidebar_rows(&history, &HashSet::from([sessions[2].id])),
            [2, 0, 1].map(|index| SidebarRow::Session(sessions[index].id))
        );
        pins.remove(&sessions[0].id);
        pins.remove(&sessions[2].id);
        // A pin in another project must not leave an empty heading behind.
        assert_eq!(
            grouped_sidebar_rows(&history, Some(&dates), &pins),
            vec![
                SidebarRow::DateHeader(SidebarDateGroup::Today),
                SidebarRow::Session(sessions[0].id),
                SidebarRow::DateHeader(week(date(2026, 10, 19), date(2026, 10, 23))),
                SidebarRow::Session(sessions[1].id),
                SidebarRow::DateHeader(week(date(2026, 10, 12), date(2026, 10, 18))),
                SidebarRow::Session(sessions[2].id),
            ]
        );
    }

    #[test]
    fn sidebar_groups_change_at_midnight_without_session_edits() {
        let before = SidebarDateBoundaries::at(calendar_time(2026, 11, 1, 23));
        let after = SidebarDateBoundaries::at(calendar_time(2026, 11, 2, 0));
        let timestamp = calendar_time(2026, 11, 1, 12).timestamp() as u64;

        assert_ne!(before, after);
        assert_eq!(before.tomorrow, after.groups[0].0);
        assert_eq!(before.group(timestamp), SidebarDateGroup::Today);
        assert_eq!(after.group(timestamp), SidebarDateGroup::Yesterday);
    }

    #[test]
    fn sidebar_date_changes_keep_the_viewport_on_the_same_session() {
        let session = SidebarRow::Session(Uuid::from_u128(1));
        let grouped = [SidebarRow::DateHeader(SidebarDateGroup::Today), session];
        assert!(
            sidebar_remapped_scroll_offset(&[session], &grouped, ListOffset::default()).is_none()
        );
        let offset = sidebar_remapped_scroll_offset(
            &[session],
            &grouped,
            ListOffset {
                item_ix: 0,
                offset_in_item: px(7.0),
            },
        )
        .unwrap();
        assert_eq!(offset.item_ix, 1);
        assert_eq!(offset.offset_in_item, px(7.0));

        let tomorrow = [SidebarRow::DateHeader(SidebarDateGroup::Yesterday), session];
        let offset = sidebar_remapped_scroll_offset(
            &grouped,
            &tomorrow,
            ListOffset {
                item_ix: 0,
                offset_in_item: px(7.0),
            },
        )
        .unwrap();
        assert_eq!(offset.item_ix, 1);
        assert_eq!(offset.offset_in_item, Pixels::ZERO);
    }

    #[test]
    fn sidebar_recency_uses_last_reply_with_creation_fallback() {
        let project_id = Uuid::new_v4();
        let mut renamed_old_session = AgentSession::new(project_id, ProviderKind::Codex);
        renamed_old_session.created_at = 10;
        renamed_old_session.last_reply_at = Some(20);
        renamed_old_session.updated_at = 1_000;

        let mut newer_unanswered_session = AgentSession::new(project_id, ProviderKind::Codex);
        newer_unanswered_session.created_at = 30;
        newer_unanswered_session.last_reply_at = None;
        newer_unanswered_session.updated_at = 30;

        assert_eq!(sidebar_session_timestamp(&renamed_old_session), 20);
        assert_eq!(sidebar_session_timestamp(&newer_unanswered_session), 30);

        let mut sessions = vec![&renamed_old_session, &newer_unanswered_session];
        sort_sidebar_sessions(&mut sessions, SidebarOrdering::Newest);
        assert_eq!(sessions[0].id, newer_unanswered_session.id);

        sort_sidebar_sessions(&mut sessions, SidebarOrdering::Oldest);
        assert_eq!(sessions[0].id, renamed_old_session.id);
    }

    #[test]
    fn sidebar_places_new_response_forks_above_their_source() {
        let project_id = Uuid::new_v4();
        let mut source = AgentSession::new(project_id, ProviderKind::Codex);
        source.begin_turn("Check network connectivity");
        source.mark_active_turn_provider_started();
        source.finish_active_turn(TurnStatus::Completed);
        source.created_at = 10;
        source.last_reply_at = Some(20);

        let fork = |title: &str| {
            source
                .fork_through_turn(
                    1,
                    ProviderResumeCursor::Codex {
                        thread_id: Uuid::new_v4().to_string(),
                    },
                    title,
                )
                .unwrap()
        };
        let first_fork = fork("Network Connectivity Test (2)");
        let mut second_fork = fork("Network Connectivity Test (3)");
        // Rapid forks can share the same second-resolution creation time.
        second_fork.created_at = first_fork.created_at;

        let stored = [&source, &first_fork, &second_fork];
        for (ordering, expected) in [
            (
                SidebarOrdering::Newest,
                [second_fork.id, first_fork.id, source.id],
            ),
            (
                SidebarOrdering::Oldest,
                [source.id, first_fork.id, second_fork.id],
            ),
        ] {
            let mut sorted = stored.to_vec();
            sort_sidebar_sessions(&mut sorted, ordering);
            assert_eq!(
                sorted.iter().map(|session| session.id).collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn sidebar_history_follows_the_selected_project_and_preserves_ordering() {
        let projects = ["first", "second", "empty"]
            .map(|name| Project::from_path(Path::new("/work").join(name)));
        let started = |project_id, timestamp| {
            let mut session = AgentSession::new(project_id, ProviderKind::Codex);
            session.push_message(MessageRole::User, "Started task");
            session.created_at = timestamp;
            session
        };
        let sessions = vec![
            started(projects[0].id, 10),
            started(projects[1].id, 30),
            started(projects[0].id, 20),
            AgentSession::new(projects[0].id, ProviderKind::Codex),
        ];
        let filtered = |removed: &HashSet<Uuid>, filter, ordering| {
            selected_sidebar_sessions(&sessions, &projects, removed, filter, None, ordering)
                .iter()
                .map(|session| session.id)
                .collect::<Vec<_>>()
        };
        let history = |selected, ordering| {
            filtered(
                &HashSet::new(),
                SidebarProjectFilter::Project(selected),
                ordering,
            )
        };

        assert_eq!(
            history(projects[0].id, SidebarOrdering::Newest),
            vec![sessions[2].id, sessions[0].id]
        );
        assert_eq!(
            history(projects[1].id, SidebarOrdering::Newest),
            vec![sessions[1].id]
        );
        assert_eq!(
            history(projects[0].id, SidebarOrdering::Oldest),
            vec![sessions[0].id, sessions[2].id]
        );
        assert!(history(projects[2].id, SidebarOrdering::Newest).is_empty());
        assert!(history(Uuid::new_v4(), SidebarOrdering::Newest).is_empty());
        // "All projects" shows every project's tasks, minus removed projects.
        assert_eq!(
            filtered(
                &HashSet::new(),
                SidebarProjectFilter::All,
                SidebarOrdering::Newest
            ),
            vec![sessions[1].id, sessions[2].id, sessions[0].id]
        );
        assert_eq!(
            filtered(
                &HashSet::from([projects[1].id]),
                SidebarProjectFilter::All,
                SidebarOrdering::Newest
            ),
            vec![sessions[2].id, sessions[0].id]
        );
    }

    #[test]
    fn no_project_history_includes_every_projectless_workspace() {
        let root = Path::new("/tmp/.raku/projects");
        let projects = vec![
            Project::from_path(PathBuf::from("/work/ordinary")),
            Project::from_path(root.join("2026-10-29/first")),
            Project::from_path(root.join("2026-10-30/second")),
        ];
        let sessions = projects
            .iter()
            .enumerate()
            .map(|(index, project)| {
                let mut session = AgentSession::new(project.id, ProviderKind::Codex);
                session.push_message(MessageRole::User, "Started task");
                session.created_at = index as u64;
                session
            })
            .collect::<Vec<_>>();
        let history = |filter| {
            selected_sidebar_sessions(
                &sessions,
                &projects,
                &HashSet::new(),
                filter,
                Some(root),
                SidebarOrdering::Newest,
            )
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            history(SidebarProjectFilter::NoProject),
            vec![sessions[2].id, sessions[1].id]
        );
        assert_eq!(
            history(SidebarProjectFilter::Project(projects[0].id)),
            vec![sessions[0].id]
        );
        assert_eq!(
            history(SidebarProjectFilter::All),
            vec![sessions[2].id, sessions[1].id, sessions[0].id]
        );
    }

    #[test]
    fn projectless_sidebar_projects_are_paths_under_the_workspace_root() {
        let root = Path::new("/tmp/.raku/projects");
        let projectless = Project {
            id: Uuid::from_u128(1),
            name: "Task".to_owned(),
            path: root.join("2026-08-23/task"),
            created_at: 0,
        };
        let ordinary = Project {
            id: Uuid::from_u128(2),
            name: "Ordinary".to_owned(),
            path: PathBuf::from("/tmp/dev/ordinary"),
            created_at: 0,
        };

        assert!(sidebar_project_is_projectless(&projectless, Some(root)));
        assert!(!sidebar_project_is_projectless(&ordinary, Some(root)));
        assert!(!sidebar_project_is_projectless(&projectless, None));
    }

    #[test]
    fn pre_rename_projectless_tasks_stay_listed_after_their_project_is_removed() {
        let root = Path::new("/Users/me/.raku/projects");
        let mut project = Project::from_path(PathBuf::from(
            "/Users/me/.waku/projects/2026-10-25/new-chat-4",
        ));
        project.name = Project::PROJECTLESS_NAME.to_owned();
        let mut session = AgentSession::new(project.id, ProviderKind::Pi);
        session.push_message(MessageRole::User, "Started task");
        let projects = [project];
        let removed = HashSet::from([projects[0].id]);
        let sessions = [session];

        for filter in [SidebarProjectFilter::All, SidebarProjectFilter::NoProject] {
            let listed = selected_sidebar_sessions(
                &sessions,
                &projects,
                &removed,
                filter,
                Some(root),
                SidebarOrdering::Newest,
            );
            assert_eq!(listed.len(), 1, "{filter:?}");
        }
    }

    #[test]
    fn pending_session_replaces_sidebar_selection_immediately() {
        let current = Uuid::from_u128(1);
        let pending = Uuid::from_u128(2);

        assert!(!sidebar_session_selected(
            Some(current),
            Some(pending),
            current
        ));
        assert!(sidebar_session_selected(
            Some(current),
            Some(pending),
            pending
        ));
        assert!(sidebar_session_selected(Some(current), None, current));
    }

    #[test]
    fn selected_session_uses_nearest_bottom_edge_for_an_unmeasured_lower_row() {
        let target = Uuid::from_u128(31);
        let rows: Vec<_> = (1..=40)
            .map(|id| SidebarRow::Session(Uuid::from_u128(id)))
            .collect();

        let index = sidebar_session_row_index(&rows, target).unwrap();
        let offset = sidebar_bottom_aligned_offset(&rows, index, px(400.0));

        assert_eq!(index, 30);
        assert_eq!(offset.item_ix, 18);
        assert_eq!(offset.offset_in_item, px(29.0));
        let visible_height = (offset.item_ix..=index)
            .map(|ix| sidebar_row_height(&rows, ix))
            .fold(Pixels::ZERO, |height, row| height + row)
            - offset.offset_in_item;
        assert_eq!(visible_height, px(400.0));
        assert_eq!(sidebar_session_row_index(&rows, Uuid::from_u128(41)), None);
    }

    #[test]
    fn selected_session_reveal_accounts_for_date_headers() {
        let target = Uuid::from_u128(15);
        let mut rows = vec![SidebarRow::DateHeader(SidebarDateGroup::Today)];
        rows.extend((1..=10).map(|id| SidebarRow::Session(Uuid::from_u128(id))));
        rows.push(SidebarRow::DateHeader(SidebarDateGroup::Yesterday));
        rows.extend((11..=20).map(|id| SidebarRow::Session(Uuid::from_u128(id))));

        let index = sidebar_session_row_index(&rows, target).unwrap();
        let offset = sidebar_bottom_aligned_offset(&rows, index, px(200.0));

        assert_eq!(index, 16);
        // Five sessions plus the gapped "Last Week" heading.
        assert_eq!(offset.item_ix, 11);
        assert_eq!(offset.offset_in_item, px(6.0));
        let visible_height = (offset.item_ix..=index)
            .map(|ix| sidebar_row_height(&rows, ix))
            .fold(Pixels::ZERO, |height, row| height + row)
            - offset.offset_in_item;
        assert_eq!(visible_height, px(200.0));
    }

    #[test]
    fn sidebar_session_indicates_finished_only_when_idle_unselected_and_finished() {
        let session_id = Uuid::from_u128(42);
        let mut finished = HashSet::new();
        finished.insert(session_id);

        // When in finished set, unselected, and idle: returns true
        assert!(sidebar_session_indicates_finished(
            &finished,
            false,
            SessionStatus::Idle,
            session_id
        ));

        // When currently selected: returns false
        assert!(!sidebar_session_indicates_finished(
            &finished,
            true,
            SessionStatus::Idle,
            session_id
        ));

        // When working or connecting: returns false
        assert!(!sidebar_session_indicates_finished(
            &finished,
            false,
            SessionStatus::Working,
            session_id
        ));
        assert!(!sidebar_session_indicates_finished(
            &finished,
            false,
            SessionStatus::Connecting,
            session_id
        ));

        // When waiting or background or failed: returns false
        assert!(!sidebar_session_indicates_finished(
            &finished,
            false,
            SessionStatus::Waiting,
            session_id
        ));
        assert!(!sidebar_session_indicates_finished(
            &finished,
            false,
            SessionStatus::Background,
            session_id
        ));
        assert!(!sidebar_session_indicates_finished(
            &finished,
            false,
            SessionStatus::Failed,
            session_id
        ));

        // When not in finished set: returns false
        let other_session = Uuid::from_u128(99);
        assert!(!sidebar_session_indicates_finished(
            &finished,
            false,
            SessionStatus::Idle,
            other_session
        ));
    }

    #[gpui::test]
    fn sidebar_session_menu_items_has_copy_and_export_submenus(cx: &mut gpui::TestAppContext) {
        let session_id = Uuid::new_v4();
        let targets: Rc<[(Uuid, SharedString)]> = Rc::from([(Uuid::new_v4(), "Other".into())]);
        let items = sidebar_session_menu_items(
            session_id,
            false,
            false,
            None,
            &targets,
            WeakEntity::new_invalid(),
        );
        assert_eq!(items.len(), 11);

        match &items[0] {
            MenuItem::Entry { label, .. } => assert_eq!(label, tr!("common.rename").as_str()),
            _ => panic!("expected rename entry"),
        }
        match &items[1] {
            MenuItem::Entry { label, .. } => {
                assert_eq!(label, tr!("session.generate_title").as_str())
            }
            _ => panic!("expected generate title entry"),
        }
        assert!(matches!(&items[2], MenuItem::Separator));
        match &items[3] {
            MenuItem::Entry { label, .. } => assert_eq!(label, tr!("session.pin").as_str()),
            _ => panic!("expected pin entry"),
        }
        match &items[4] {
            MenuItem::Entry { label, .. } => {
                assert_eq!(label, tr!("session.add_favorite").as_str())
            }
            _ => panic!("expected add to favorites entry"),
        }
        assert!(matches!(&items[5], MenuItem::Separator));

        // Move submenu
        match &items[6] {
            MenuItem::Submenu { label, items, .. } => {
                assert_eq!(label, tr!("session.move_to_project").as_str());
                let sub_items = cx.update(|cx| items(cx));
                assert_eq!(sub_items.len(), 1);
                assert!(matches!(&sub_items[0], MenuItem::Entry { label, .. } if label == "Other"));
            }
            _ => panic!("expected move submenu"),
        }

        // Copy submenu
        match &items[7] {
            MenuItem::Submenu { label, items, .. } => {
                assert_eq!(label, tr!("common.copy").as_str());
                let sub_items = cx.update(|cx| items(cx));
                assert_eq!(sub_items.len(), 3);
                match &sub_items[0] {
                    MenuItem::Entry { label, .. } => {
                        assert_eq!(label, tr!("session.copy_conversation").as_str())
                    }
                    _ => panic!("expected copy conversation entry"),
                }
                match &sub_items[1] {
                    MenuItem::Entry { label, .. } => {
                        assert_eq!(label, tr!("session.copy_all").as_str())
                    }
                    _ => panic!("expected copy all entry"),
                }
                match &sub_items[2] {
                    MenuItem::Entry { label, .. } => {
                        assert_eq!(label, tr!("session.copy_deeplink").as_str())
                    }
                    _ => panic!("expected copy deeplink entry"),
                }
            }
            _ => panic!("expected copy submenu"),
        }

        // Export submenu
        match &items[8] {
            MenuItem::Submenu { label, items, .. } => {
                assert_eq!(label, tr!("common.export").as_str());
                let sub_items = cx.update(|cx| items(cx));
                assert_eq!(sub_items.len(), 2);
                match &sub_items[0] {
                    MenuItem::Entry { label, .. } => {
                        assert_eq!(label, tr!("session.export_conversation").as_str())
                    }
                    _ => panic!("expected export conversation entry"),
                }
                match &sub_items[1] {
                    MenuItem::Entry { label, .. } => {
                        assert_eq!(label, tr!("session.export_all").as_str())
                    }
                    _ => panic!("expected export all entry"),
                }
            }
            _ => panic!("expected export submenu"),
        }

        assert!(matches!(&items[9], MenuItem::Separator));
        match &items[10] {
            MenuItem::Entry { label, .. } => assert_eq!(label, tr!("common.remove").as_str()),
            _ => panic!("expected remove entry"),
        }

        let pinned_items = sidebar_session_menu_items(
            session_id,
            true,
            true,
            None,
            &Rc::default(),
            WeakEntity::new_invalid(),
        );
        assert!(
            matches!(&pinned_items[6], MenuItem::Entry { disabled: true, .. }),
            "with nowhere to go the entry stays, greyed"
        );
        let automation_items = sidebar_session_menu_items(
            session_id,
            false,
            false,
            Some((true, false)),
            &targets,
            WeakEntity::new_invalid(),
        );
        assert!(automation_items.iter().all(|item| !matches!(
            item,
            MenuItem::Submenu { label, .. } if label == tr!("session.move_to_project").as_str()
        )));
        match &pinned_items[3] {
            MenuItem::Entry { label, .. } => assert_eq!(label, tr!("session.unpin").as_str()),
            _ => panic!("expected unpin entry"),
        }
        match &pinned_items[4] {
            MenuItem::Entry { label, .. } => {
                assert_eq!(label, tr!("session.remove_favorite").as_str())
            }
            _ => panic!("expected remove from favorites entry"),
        }
    }

    #[test]
    fn sidebar_sticky_header_sticks_and_pushes_across_group_gap() {
        use SidebarDateGroup::*;

        assert_eq!(sidebar_sticky_header(&[], ListOffset::default()), None);

        let headerless = [
            SidebarRow::Session(Uuid::from_u128(1)),
            SidebarRow::Session(Uuid::from_u128(2)),
        ];
        assert_eq!(
            sidebar_sticky_header(
                &headerless,
                ListOffset {
                    item_ix: 1,
                    offset_in_item: px(10.0),
                },
            ),
            None
        );

        let rows = [
            SidebarRow::PinnedHeader,
            SidebarRow::Session(Uuid::from_u128(1)),
            SidebarRow::DateHeader(Today),
            SidebarRow::Session(Uuid::from_u128(2)),
            SidebarRow::Session(Uuid::from_u128(3)),
            SidebarRow::DateHeader(Yesterday),
            SidebarRow::Session(Uuid::from_u128(4)),
        ];

        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.0),
                },
            ),
            None
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 0,
                    offset_in_item: px(1.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::PinnedHeader,
                top_offset: px(0.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 1,
                    offset_in_item: px(0.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::PinnedHeader,
                top_offset: px(0.0),
            })
        );
        // Row 2 has an 8px top gap, so its body starts at 25 + 8 = 33px when row 1 is offset by 8px.
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 1,
                    offset_in_item: px(8.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::PinnedHeader,
                top_offset: px(0.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 1,
                    offset_in_item: px(9.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::PinnedHeader,
                top_offset: px(-1.0),
            })
        );
        // While scrolling through row 2's 8px top gap, PinnedHeader keeps sliding out.
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 2,
                    offset_in_item: px(0.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::PinnedHeader,
                top_offset: px(-25.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 2,
                    offset_in_item: px(7.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::PinnedHeader,
                top_offset: px(-32.0),
            })
        );
        // At offset_in_item == 8, row 2's body sits flush at y = 0 and PinnedHeader has cleared.
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 2,
                    offset_in_item: px(8.0),
                },
            ),
            None
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 2,
                    offset_in_item: px(9.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::DateHeader(Today),
                top_offset: px(0.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 4,
                    offset_in_item: px(0.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::DateHeader(Today),
                top_offset: px(0.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 4,
                    offset_in_item: px(15.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::DateHeader(Today),
                top_offset: px(-7.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 5,
                    offset_in_item: px(0.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::DateHeader(Today),
                top_offset: px(-25.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 5,
                    offset_in_item: px(8.0),
                },
            ),
            None
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: 6,
                    offset_in_item: px(12.0),
                },
            ),
            Some(SidebarStickyHeader {
                row: SidebarRow::DateHeader(Yesterday),
                top_offset: px(0.0),
            })
        );
        assert_eq!(
            sidebar_sticky_header(
                &rows,
                ListOffset {
                    item_ix: rows.len(),
                    offset_in_item: px(0.0),
                },
            ),
            None
        );
    }

    #[test]
    fn sidebar_reveal_offset_clears_sticky_header() {
        let rows = [
            SidebarRow::DateHeader(SidebarDateGroup::Today),
            SidebarRow::Session(Uuid::from_u128(1)),
            SidebarRow::Session(Uuid::from_u128(2)),
            SidebarRow::DateHeader(SidebarDateGroup::Yesterday),
            SidebarRow::Session(Uuid::from_u128(3)),
            SidebarRow::Session(Uuid::from_u128(4)),
        ];

        let inset = sidebar_sticky_reveal_inset(&rows, 1, px(200.0));
        assert_eq!(inset, px(SIDEBAR_SESSION_ROW_HEIGHT));
        let first_after_top_header = sidebar_top_aligned_offset(&rows, 1, inset);
        assert_eq!(first_after_top_header.item_ix, 0);
        assert_eq!(first_after_top_header.offset_in_item, px(0.0));

        let first_after_gapped_header = sidebar_top_aligned_offset(&rows, 4, inset);
        assert_eq!(first_after_gapped_header.item_ix, 3);
        assert_eq!(
            first_after_gapped_header.offset_in_item,
            px(SIDEBAR_GROUP_GAP)
        );

        let mid_group = sidebar_top_aligned_offset(&rows, 5, inset);
        assert_eq!(mid_group.item_ix, 4);
        assert_eq!(mid_group.offset_in_item, px(0.0));

        let headerless = [
            SidebarRow::Session(Uuid::from_u128(10)),
            SidebarRow::Session(Uuid::from_u128(11)),
            SidebarRow::Session(Uuid::from_u128(12)),
        ];
        assert_eq!(
            sidebar_sticky_reveal_inset(&headerless, 2, px(200.0)),
            Pixels::ZERO
        );
        let headerless_offset = sidebar_top_aligned_offset(&headerless, 2, Pixels::ZERO);
        assert_eq!(headerless_offset.item_ix, 2);
        assert_eq!(headerless_offset.offset_in_item, px(0.0));

        // Tiny viewport clamps inset to remaining height above the revealed row.
        let clamped_inset = sidebar_sticky_reveal_inset(&rows, 5, px(48.0));
        assert_eq!(clamped_inset, px(15.0));
        let clamped_offset = sidebar_top_aligned_offset(&rows, 5, clamped_inset);
        assert_eq!(clamped_offset.item_ix, 4);
        assert_eq!(clamped_offset.offset_in_item, px(18.0));
        assert_eq!(
            sidebar_sticky_reveal_inset(&rows, 5, px(20.0)),
            Pixels::ZERO
        );
    }

    #[gpui::test]
    fn sidebar_sticky_header_blocks_clicks_passes_scroll_and_reveals_below_header(
        cx: &mut gpui::TestAppContext,
    ) {
        struct StickyHeaderHarness {
            list_state: ListState,
            rows: Rc<Vec<SidebarRow>>,
            clicked: Rc<RefCell<Vec<Uuid>>>,
        }

        impl Render for StickyHeaderHarness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                let rows = self.rows.clone();
                let sticky_rows = self.rows.clone();
                let clicked = self.clicked.clone();
                div()
                    .w(px(240.0))
                    .h(px(200.0))
                    .relative()
                    .overflow_hidden()
                    .bg(theme.sidebar)
                    .child(
                        div().px(px(10.0)).size_full().child(
                            list(self.list_state.clone(), move |index, _, _| {
                                match rows.get(index) {
                                    Some(
                                        row
                                        @ (SidebarRow::PinnedHeader | SidebarRow::DateHeader(_)),
                                    ) => render_sidebar_section_header(
                                        row.section_label().unwrap_or_default(),
                                        sidebar_row_height(&rows, index),
                                        theme.text_tertiary,
                                    )
                                    .into_any_element(),
                                    Some(SidebarRow::Session(session_id)) => {
                                        let session_id = *session_id;
                                        let clicked = clicked.clone();
                                        div()
                                            .w_full()
                                            .pb(px(SIDEBAR_SESSION_ROW_GAP))
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "sticky-test-row-{session_id}"
                                                    )))
                                                    .w_full()
                                                    .h(px(SIDEBAR_SESSION_CARD_HEIGHT))
                                                    .on_click(move |_, _, _| {
                                                        clicked.borrow_mut().push(session_id);
                                                    }),
                                            )
                                            .into_any_element()
                                    }
                                    None => div().into_any_element(),
                                }
                            })
                            .size_full()
                            .pb(px(10.0)),
                        ),
                    )
                    .child(render_sidebar_sticky_header(
                        self.list_state.clone(),
                        sticky_rows,
                        theme.sidebar,
                        theme.text_tertiary,
                    ))
            }
        }

        let mut initial_rows = vec![SidebarRow::DateHeader(SidebarDateGroup::Today)];
        initial_rows.extend((1..=10).map(|id| SidebarRow::Session(Uuid::from_u128(id))));
        initial_rows.push(SidebarRow::DateHeader(SidebarDateGroup::Yesterday));
        initial_rows.extend((11..=20).map(|id| SidebarRow::Session(Uuid::from_u128(id))));

        let list_state = ListState::new(0, ListAlignment::Top, px(256.0));
        list_state.reset(initial_rows.len());
        list_state.set_size_hints(
            0..initial_rows.len(),
            (0..initial_rows.len()).map(|index| Some(sidebar_row_height(&initial_rows, index))),
        );
        let clicked = Rc::new(RefCell::new(Vec::new()));

        let (harness, cx) = cx.add_window_view(|_, _| StickyHeaderHarness {
            list_state: list_state.clone(),
            rows: Rc::new(initial_rows),
            clicked: clicked.clone(),
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sidebar-sticky-header").is_none());

        // Scroll past row 0 so the sticky header overlays the underlying rows.
        harness.update(cx, |view, cx| {
            view.list_state.scroll_to(ListOffset {
                item_ix: 2,
                offset_in_item: px(10.0),
            });
            cx.notify();
        });
        cx.run_until_parked();

        let sticky_bounds = cx
            .debug_bounds("sidebar-sticky-header")
            .expect("sticky header should render while scrolled");
        assert_eq!(sticky_bounds.size.height, px(SIDEBAR_SESSION_ROW_HEIGHT));

        // Clicking the sticky header must not hit the session row behind it.
        cx.simulate_click(sticky_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(clicked.borrow().is_empty());

        // Clicking a row below the sticky header still selects it.
        let visible_row_bounds = list_state
            .bounds_for_item(4)
            .expect("row 4 should be visible below sticky header");
        assert!(visible_row_bounds.top() >= sticky_bounds.bottom());
        cx.simulate_click(visible_row_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(clicked.borrow().as_slice(), &[Uuid::from_u128(4)]);
        clicked.borrow_mut().clear();

        // Scrolling over the sticky header must still scroll the list underneath.
        let before_wheel = list_state.scroll_px_offset_for_scrollbar().y;
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: sticky_bounds.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-66.0))),
            ..Default::default()
        });
        cx.run_until_parked();
        assert!(list_state.scroll_px_offset_for_scrollbar().y < before_wheel);

        // Revealing a row partially tucked behind the sticky header places it below the header.
        harness.update(cx, |view, cx| {
            view.list_state.scroll_to(ListOffset {
                item_ix: 3,
                offset_in_item: px(12.0),
            });
            cx.notify();
        });
        cx.run_until_parked();
        let tucked_bounds = list_state
            .bounds_for_item(4)
            .expect("row 4 should be partially behind sticky header");
        assert!(
            tucked_bounds.top()
                < list_state.viewport_bounds().top() + px(SIDEBAR_SESSION_ROW_HEIGHT)
        );

        harness.update(cx, |view, cx| {
            reveal_sidebar_list_row(&view.list_state, &view.rows, 4);
            cx.notify();
        });
        cx.run_until_parked();
        let revealed_bounds = list_state
            .bounds_for_item(4)
            .expect("row 4 should remain visible after reveal");
        assert!(
            revealed_bounds.top()
                >= list_state.viewport_bounds().top() + px(SIDEBAR_SESSION_ROW_HEIGHT)
        );

        let stable_top = list_state.logical_scroll_top();
        harness.update(cx, |view, cx| {
            reveal_sidebar_list_row(&view.list_state, &view.rows, 4);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(list_state.logical_scroll_top().item_ix, stable_top.item_ix);
        assert_eq!(
            list_state.logical_scroll_top().offset_in_item,
            stable_top.offset_in_item
        );

        // Shrinking the list so it fits without scrolling clamps inside List::prepaint;
        // the sticky header reads the clamped offset on the very same frame and disappears.
        harness.update(cx, |view, cx| {
            view.list_state.scroll_to(ListOffset {
                item_ix: 2,
                offset_in_item: px(10.0),
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sidebar-sticky-header").is_some());

        harness.update(cx, |view, cx| {
            let short_rows = view.rows[..5].to_vec();
            let old_len = view.rows.len();
            view.rows = Rc::new(short_rows);
            view.list_state.splice(5..old_len, 0);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(list_state.logical_scroll_top().item_ix, 0);
        assert_eq!(list_state.logical_scroll_top().offset_in_item, px(0.0));
        assert!(cx.debug_bounds("sidebar-sticky-header").is_none());
    }

    #[test]
    fn sidebar_session_status_fingerprint_tracks_subagent_waiting_state() {
        assert_ne!(
            sidebar_session_status_fingerprint(SessionStatus::Working, false, false),
            sidebar_session_status_fingerprint(SessionStatus::Working, false, true),
        );
        assert_ne!(
            sidebar_session_status_fingerprint(SessionStatus::Working, false, true),
            sidebar_session_status_fingerprint(SessionStatus::Working, true, false),
        );
    }
}
