//! Project navigation and cross-project task views. The two lists share one
//! cached sidebar pane and the same snapshot of task activity.
use super::*;
use SidebarProjectFilter as Filter;

const PROJECTS_WIDTH: f32 = 180.;
const ROW_HEIGHT: f32 = 32.;
const ROW_GAP: f32 = 2.;

#[derive(Default, Clone, Copy)]
struct Activity {
    running: usize,
    waiting: usize,
    unread: usize,
}

pub(super) struct ProjectRow {
    filter: Filter,
    name: SharedString,
    activity: Activity,
}

pub(super) struct Navigation {
    pub(super) slide: render::ProjectSlide,
    pub(super) global: Option<Filter>,
    pub(super) show_during_review: bool,
    pub(super) positions: HashMap<Uuid, ListOffset>,
    pub(super) history_offsets: RefCell<HashMap<Filter, ListOffset>>,
    pub(super) names: RefCell<HashMap<Uuid, SharedString>>,
    pub(super) projectless_root: Option<PathBuf>,
    rows: RefCell<Rc<Vec<ProjectRow>>>,
    list: ListState,
    scrollbar: Rc<ScrollbarState>,
    focus: FocusHandle,
    projects_group: FocusHandle,
    pub(super) projects_toggle: FocusHandle,
    cursor: Cell<Option<Filter>>,
    last_selection: Cell<Option<Filter>>,
}

#[derive(Clone, Copy)]
pub(super) enum SidebarAction {
    Search,
    AddProject,
    Settings,
}

impl ProjectRow {
    fn render(
        &self,
        index: usize,
        selected: Filter,
        cursor: Option<Filter>,
        theme: Theme,
    ) -> Stateful<Div> {
        let filter = self.filter;
        let glyph = match filter {
            Filter::All => "icons/ant/messages.svg",
            Filter::NeedsInput => "icons/alert-bold.svg",
            Filter::Running => "icons/play-bold.svg",
            Filter::NoProject => "icons/folder-dashed.svg",
            Filter::Project(_) => "icons/folder.svg",
        };
        let mut item = div()
            .id(("project-list-row", index))
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(7.))
            .rounded(px(7.))
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_default()
            .text_size(sp(13.))
            .text_color(theme.text)
            .when(selected == filter, |el| {
                el.bg(theme.sidebar_item_background)
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(selected != filter, |el| {
                el.hover(|style| style.bg(theme.sidebar_item_hover))
                    .when(cursor == Some(filter), |el| el.bg(theme.sidebar_item_hover))
            })
            .child(icon(
                glyph,
                15.,
                if selected == filter {
                    theme.accent
                } else {
                    theme.text_secondary
                },
            ))
            .child(div().min_w_0().flex_1().truncate().child(self.name.clone()));
        for (count, symbol, label) in [
            (
                self.activity.waiting,
                "icons/alert-bold.svg",
                "sidebar.needs_input",
            ),
            (
                self.activity.running,
                "icons/play-bold.svg",
                "sidebar.running",
            ),
        ] {
            if count == 0 {
                continue;
            }
            let smart = matches!(filter, Filter::Running | Filter::NeedsInput);
            item = item.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .flex_none()
                    .text_size(sp(12.))
                    .text_color(theme.text_secondary)
                    .when(!smart, |el| {
                        el.child(icon(symbol, 11., theme.text_secondary))
                    })
                    .child(count.to_string())
                    .id((label, index))
                    .tooltip(Tooltip::text(tr!(label))),
            );
        }
        if self.activity.unread > 0 {
            item = item.child(
                div()
                    .flex_none()
                    .size(px(6.))
                    .rounded_full()
                    .bg(theme.accent),
            );
        }
        item
    }
}

impl Navigation {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            slide: render::ProjectSlide::default(),
            global: None,
            show_during_review: false,
            positions: HashMap::new(),
            history_offsets: RefCell::default(),
            names: RefCell::default(),
            projectless_root: crate::projectless::workspace_root(),
            rows: RefCell::default(),
            list: ListState::new(0, ListAlignment::Top, px(128.)),
            scrollbar: ScrollbarState::new(),
            focus: cx.focus_handle(),
            projects_group: cx.focus_handle(),
            projects_toggle: cx.focus_handle(),
            cursor: Cell::new(None),
            last_selection: Cell::new(None),
        }
    }
}

fn project_width(
    viewport: f32,
    preference: Option<bool>,
    sessions_width: f32,
    right: Option<f32>,
    show_during_review: bool,
) -> f32 {
    // Keep a useful reading width by default. Temporarily hiding projects
    // during review must never overwrite the user's normal layout.
    let remaining = viewport - PROJECTS_WIDTH - sessions_width;
    if !preference.unwrap_or(viewport >= 1080.) && !show_during_review {
        return 0.;
    }
    if let Some(width) = right {
        if remaining - width < 600. && !show_during_review {
            return 0.;
        }
        // Explicitly showing all four columns still honors the panel minima.
        return PROJECTS_WIDTH.min(
            (viewport - MAIN_PANEL_MIN_WIDTH - RIGHT_PANEL_MIN_WIDTH - SIDEBAR_MIN_WIDTH).max(0.),
        );
    }
    PROJECTS_WIDTH
}

#[derive(Default)]
pub(super) struct TaskSignals {
    waiting: HashSet<Uuid>,
    live: HashSet<Uuid>,
    finished: HashSet<Uuid>,
}

/// Classify tasks once for both columns. A hidden child's permission request
/// belongs to the task that can answer it and takes priority over running.
pub(super) fn project_snapshot<'a>(
    sessions: &'a [AgentSession],
    projects: &[Project],
    removed: &HashSet<Uuid>,
    root: Option<&Path>,
    filter: Filter,
    signals: &TaskSignals,
) -> (Vec<ProjectRow>, Vec<&'a AgentSession>) {
    let mut rows = vec![];
    let mut by_project = HashMap::new();
    for project in projects {
        if sidebar::sidebar_project_is_projectless(project, root) {
            by_project.insert(project.id, Filter::NoProject);
        } else if !removed.contains(&project.id) {
            let key = Filter::Project(project.id);
            by_project.insert(project.id, key);
            rows.push(ProjectRow {
                filter: key,
                name: project.name.clone().into(),
                activity: Activity::default(),
            });
        }
    }
    let mut counts = HashMap::<Filter, Activity>::new();
    let mut members = Vec::new();
    let mut total = Activity::default();
    for task in sessions {
        let Some(key) = by_project.get(&task.project_id) else {
            continue;
        };
        if !task.is_listed_task() {
            continue;
        }
        let activity = counts.entry(*key).or_default();
        let view = if task.status == SessionStatus::Waiting || signals.waiting.contains(&task.id) {
            activity.waiting += 1;
            total.waiting += 1;
            Some(Filter::NeedsInput)
        } else if task.is_busy() || signals.live.contains(&task.id) {
            activity.running += 1;
            total.running += 1;
            Some(Filter::Running)
        } else {
            if signals.finished.contains(&task.id) {
                activity.unread += 1;
            }
            None
        };
        if filter == Filter::All || filter == *key || view == Some(filter) {
            members.push(task);
        }
    }
    for row in &mut rows {
        row.activity = counts.remove(&row.filter).unwrap_or_default();
    }
    let mut visible = vec![
        ProjectRow {
            filter: Filter::All,
            name: tr!("sidebar.all_sessions").into(),
            activity: Activity::default(),
        },
        ProjectRow {
            filter: Filter::NeedsInput,
            name: tr!("sidebar.needs_input").into(),
            activity: Activity {
                waiting: total.waiting,
                ..Activity::default()
            },
        },
        ProjectRow {
            filter: Filter::Running,
            name: tr!("sidebar.running").into(),
            activity: Activity {
                running: total.running,
                ..Activity::default()
            },
        },
        ProjectRow {
            filter: Filter::NoProject,
            name: tr!("project.no_project_name").into(),
            activity: counts.remove(&Filter::NoProject).unwrap_or_default(),
        },
    ];
    visible.extend(rows);
    (visible, members)
}

fn project_target(
    filter: Filter,
    projects: &[Project],
    sessions: &[AgentSession],
    root: Option<&Path>,
    visited: &[Uuid],
) -> Option<Uuid> {
    let mut candidates = HashSet::new();
    let mut latest = None;
    let projectless: HashSet<_> = projects
        .iter()
        .filter(|project| {
            filter == Filter::NoProject && sidebar::sidebar_project_is_projectless(project, root)
        })
        .map(|project| project.id)
        .collect();
    for task in sessions {
        if task.is_child()
            || !(filter == Filter::Project(task.project_id)
                || projectless.contains(&task.project_id))
        {
            continue;
        }
        candidates.insert(task.id);
        if task.is_listed_task() {
            latest = latest.max(Some((sidebar::sidebar_session_timestamp(task), task.id)));
        }
    }
    visited
        .iter()
        .copied()
        .find(|id| candidates.contains(id))
        .or_else(|| latest.map(|(_, id)| id))
}

impl Raku {
    pub(super) fn projects_target_width(&self, window: &Window) -> f32 {
        let right = self.right_panel_visible || self.right_panel_slide.is_some();
        project_width(
            f32::from(window.viewport_size().width),
            self.state.projects_visible,
            self.sidebar_width,
            right.then_some(self.right_panel_width),
            right && self.navigation.show_during_review,
        )
    }

    pub(super) fn toggle_projects_action(
        &mut self,
        _: &ToggleProjects,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let show = self.projects_target_width(window) == 0.;
        if !show && self.navigation.projects_group.contains_focused(window, cx) {
            window.focus(&self.navigation.projects_toggle, cx);
        }
        self.navigation.show_during_review = show && self.right_panel_visible;
        self.state.projects_visible = Some(show);
        self.persist_panel_layout();
        cx.notify();
    }

    pub(super) fn remember_transcript_position(&mut self) {
        if let Some(id) = self.state.selected_session {
            let rows = self.active_transcript_rows();
            let top = rows.logical_scroll_top();
            if self.transcript_is_scrolled.get()
                && !self.transcript_anchor_following.get()
                && top.item_ix < rows.item_count()
            {
                self.navigation.positions.insert(id, top);
            } else {
                self.navigation.positions.remove(&id);
            }
        }
    }

    pub(super) fn restore_transcript_position(&mut self, id: Uuid) {
        if let Some(top) = self.navigation.positions.remove(&id)
            && top.item_ix < self.transcript_rows.item_count()
        {
            self.transcript_rows.scroll_to(top);
            self.transcript_is_scrolled.set(true);
        }
    }

    /// Browsing never moves an unsent draft to another workspace. Reuse
    /// the switcher's visit order, falling back to the latest conversation.
    pub(super) fn browse_project(&mut self, filter: Filter, cx: &mut Context<Self>) {
        self.pending_session_activation = None;
        self.navigation.cursor.set(None);
        self.navigation.global = match filter {
            Filter::All | Filter::Running | Filter::NeedsInput => Some(filter),
            _ => None,
        };
        cx.notify();
        if self.navigation.global.is_some() {
            if let Some(id) = self.state.selected_session {
                self.reveal_sidebar_session(id);
            }
            return;
        }
        let target = project_target(
            filter,
            &self.state.projects,
            &self.state.sessions,
            self.navigation.projectless_root.as_deref(),
            self.task_switcher.visit_order(),
        );
        if let Some(id) = target {
            if self.state.selected_session != Some(id) {
                self.select_session(id, cx);
            }
        } else if let Filter::Project(id) = filter {
            self.create_session_for(id, cx);
        } else {
            self.create_projectless_session(cx);
        }
    }

    /// Rebuild only on a sidebar snapshot miss. Return membership for the
    /// selected history so its list and the badges agree on child approvals.
    pub(super) fn refresh_project_rows(&self, filter: Filter) -> Vec<&AgentSession> {
        let waiting: HashSet<_> = self
            .runtimes
            .iter()
            .filter(|(_, runtime)| runtime.pending_permission.is_some())
            .filter_map(|(id, _)| self.approval_owner_of(*id))
            .collect();
        let live: HashSet<_> = self.live_subagent_parents().collect();
        let (rows, members) = project_snapshot(
            &self.state.sessions,
            &self.state.projects,
            &self.state.removed_project_ids,
            self.navigation.projectless_root.as_deref(),
            filter,
            &TaskSignals {
                waiting,
                live,
                finished: self.finished_session_ids.clone(),
            },
        );
        let mut names = self.navigation.names.borrow_mut();
        names.clear();
        if self.navigation.global.is_some() {
            names.extend(rows.iter().filter_map(|row| match row.filter {
                Filter::Project(id) => Some((id, row.name.clone())),
                _ => None,
            }));
        }
        *self.navigation.rows.borrow_mut() = Rc::new(rows);
        members
    }

    fn project_list_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.navigation.rows.borrow().clone();
        if rows.is_empty() {
            return;
        }
        let current = self
            .navigation
            .cursor
            .get()
            .unwrap_or_else(|| self.sidebar_project_filter());
        let index = rows
            .iter()
            .position(|row| row.filter == current)
            .unwrap_or(0);
        let next = match event.keystroke.key.as_str() {
            "up" => index.saturating_sub(1),
            "down" => (index + 1).min(rows.len() - 1),
            "home" => 0,
            "end" => rows.len() - 1,
            "enter" | "space" => {
                self.browse_project(rows[index].filter, cx);
                index
            }
            "escape" => {
                window.focus(&self.composer_focus(cx), cx);
                index
            }
            _ => return,
        };
        self.navigation.cursor.set(Some(rows[next].filter));
        self.navigation.list.scroll_to_reveal_item(next);
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn render_project_list(
        &self,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let nav = &self.navigation;
        let rows = nav.rows.borrow().clone();
        let selected = self.sidebar_project_filter();
        let changed = nav.last_selection.replace(Some(selected)) != Some(selected);
        let resized = nav.list.item_count() != rows.len();
        if resized {
            nav.list
                .reset_with_uniform_height(rows.len(), px(ROW_HEIGHT + ROW_GAP));
        }
        if changed || resized {
            nav.cursor.set(None);
            if let Some(index) = rows.iter().position(|row| row.filter == selected) {
                if nav.list.viewport_bounds().size.height > Pixels::ZERO {
                    nav.list.scroll_to_reveal_item(index);
                } else {
                    let list = nav.list.clone();
                    let root = window.current_view();
                    window.on_next_frame(move |_, cx| {
                        if index < list.item_count() {
                            list.scroll_to_reveal_item(index);
                            cx.notify(root);
                        }
                    });
                }
            }
        }
        let cursor = nav
            .cursor
            .get()
            .filter(|_| nav.focus.is_focused(window) && window.last_input_was_keyboard());
        let weak = cx.entity().downgrade();
        div()
            .track_focus(&nav.projects_group)
            .tab_stop(false)
            .w(px(width))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(self.window_drag_region(div().id("project-titlebar").h(px(48.)).flex_none(), cx))
            .child(
                div()
                    .id("project-navigation")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .px(px(7.))
                    .track_focus(&nav.focus)
                    .tab_index(0)
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .on_key_down(cx.listener(Self::project_list_key))
                    .child(
                        list(nav.list.clone(), move |index, _, _| {
                            let Some(row) = rows.get(index) else {
                                return div().into_any_element();
                            };
                            let filter = row.filter;
                            let item = row.render(index, selected, cursor, theme);
                            let weak = weak.clone();
                            let item = item.on_click(move |_, window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    window.focus(&this.navigation.focus, cx);
                                    this.browse_project(filter, cx);
                                });
                            });
                            div()
                                .w_full()
                                .pb(px(ROW_GAP))
                                .when(filter == Filter::NoProject, |row| {
                                    row.child(
                                        div()
                                            .px(px(7.))
                                            .h(px(34.))
                                            .flex()
                                            .items_center()
                                            .text_size(sp(12.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_secondary)
                                            .child(tr!("sidebar.projects")),
                                    )
                                })
                                .child(item)
                                .into_any_element()
                        })
                        .size_full(),
                    )
                    .child(scrollbar::vertical(&nav.list, &nav.scrollbar)),
            )
            .child(
                div()
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(self.sidebar_footer_button(SidebarAction::Search, cx))
                    .child(self.sidebar_footer_button(SidebarAction::AddProject, cx))
                    .child(self.sidebar_footer_button(SidebarAction::Settings, cx)),
            )
    }

    pub(super) fn sidebar_footer_button(
        &self,
        action: SidebarAction,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let (id, glyph, title) = match action {
            SidebarAction::Search => ("sidebar-search", "icons/search.svg", tr!("sidebar.search")),
            SidebarAction::AddProject => (
                "project-add",
                "icons/ant/folder-plus.svg",
                tr!("project.new_project"),
            ),
            SidebarAction::Settings => (
                "project-settings",
                "icons/ant/settings.svg",
                tr!("menu.settings"),
            ),
        };
        let run = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| match action {
            SidebarAction::Search => {
                this.toggle_command_palette_action(&ToggleCommandPalette, window, cx)
            }
            SidebarAction::AddProject => this.add_project(cx),
            SidebarAction::Settings => this.open_settings_action(&OpenSettings, window, cx),
        };
        div()
            .id(id)
            .tab_index(0)
            .h(px(30.))
            .px(px(6.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .gap(px(7.))
            .text_size(sp(13.))
            .text_color(theme.text_secondary)
            .cursor_default()
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .hover(|style| style.bg(theme.sidebar_item_hover))
            .child(icon(glyph, 16., theme.text_secondary))
            .child(div().flex_1().min_w_0().truncate().child(title))
            .when(matches!(action, SidebarAction::Search), |button| {
                let shortcut = crate::platform::primary_shortcut("⌘K", "Ctrl+K");
                button
                    .tooltip(Tooltip::text(tr!(
                        "sidebar.search_tasks",
                        shortcut = shortcut
                    )))
                    .child(
                        div()
                            .flex_none()
                            .text_size(sp(11.5))
                            .text_color(theme.text_secondary)
                            .child(shortcut),
                    )
            })
            .on_click(cx.listener(move |this, _, window, cx| run(this, window, cx)))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    run(this, window, cx);
                    cx.stop_propagation();
                }
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_can_collapse_while_sessions_always_fit_during_review() {
        let width = DEFAULT_SIDEBAR_WIDTH;
        assert_eq!(
            project_width(1380., None, width, None, false),
            PROJECTS_WIDTH
        );
        assert_eq!(project_width(980., None, width, None, false), 0.);
        assert_eq!(project_width(1380., Some(false), width, None, false), 0.);
        assert_eq!(
            project_width(980., Some(true), width, None, false),
            PROJECTS_WIDTH
        );
        assert_eq!(
            project_width(1380., Some(true), width, Some(460.), false),
            0.
        );
        assert_eq!(
            project_width(1900., None, width, Some(820.), false),
            PROJECTS_WIDTH
        );
        for viewport in [980., 1080., 1380., 1920.] {
            for show in [false, true] {
                let projects = project_width(viewport, Some(show), 420., Some(820.), show);
                let (history, right) =
                    fitted_panel_widths(viewport - projects, true, true, 420., 820.);
                assert_eq!(projects > 0., show);
                assert!(history >= SIDEBAR_MIN_WIDTH);
                assert!(right >= RIGHT_PANEL_MIN_WIDTH);
                assert!(viewport - projects - history - right >= MAIN_PANEL_MIN_WIDTH);
            }
        }
    }

    #[test]
    fn browsing_prefers_last_visit_then_newest_started_task_without_moving_drafts() {
        let projects = ["one", "two"].map(|name| Project::from_path(Path::new("/work").join(name)));
        let task = |time| {
            let mut task = AgentSession::new(projects[0].id, ProviderKind::Codex);
            task.push_message(MessageRole::User, "test");
            task.created_at = time;
            task
        };
        let tasks = [
            task(10),
            task(20),
            AgentSession::new(projects[0].id, ProviderKind::Codex),
            AgentSession::new(projects[1].id, ProviderKind::Codex),
        ];
        let target = |visited: &[Uuid]| {
            project_target(
                Filter::Project(projects[0].id),
                &projects,
                &tasks,
                None,
                visited,
            )
        };
        assert_eq!(target(&[]), Some(tasks[1].id));
        assert_eq!(
            target(&[tasks[3].id, tasks[0].id, tasks[1].id]),
            Some(tasks[0].id)
        );
        assert_eq!(target(&[tasks[2].id, tasks[0].id]), Some(tasks[2].id));
        assert_eq!(
            project_target(
                Filter::Project(projects[1].id),
                &projects,
                &tasks,
                None,
                &[]
            ),
            None
        );
    }

    #[test]
    fn smart_views_count_visible_tasks_and_prioritize_input_over_work() {
        let projects = ["first", "second", "removed", "loose/task"]
            .map(|name| Project::from_path(Path::new("/work").join(name)));
        let task = |index: usize, status| {
            let mut task = AgentSession::new(projects[index].id, ProviderKind::Codex);
            task.push_message(MessageRole::User, "test");
            task.status = status;
            task
        };
        let tasks = [
            task(0, SessionStatus::Working),
            task(0, SessionStatus::Idle),
            task(1, SessionStatus::Background),
            task(2, SessionStatus::Waiting),
            task(3, SessionStatus::Waiting),
            task(1, SessionStatus::Idle),
            AgentSession::new(projects[0].id, ProviderKind::Codex),
        ];
        let signals = TaskSignals {
            waiting: HashSet::from([tasks[0].id]),
            live: HashSet::from([tasks[0].id, tasks[5].id]),
            finished: HashSet::from([tasks[1].id]),
        };
        let snapshot = |filter| {
            let (rows, members) = project_snapshot(
                &tasks,
                &projects,
                &HashSet::from([projects[2].id]),
                Some(Path::new("/work/loose")),
                filter,
                &signals,
            );
            (rows, members.iter().map(|task| task.id).collect::<Vec<_>>())
        };
        let (rows, needs_input) = snapshot(Filter::NeedsInput);
        assert_eq!(needs_input, [tasks[0].id, tasks[4].id]);
        assert_eq!(snapshot(Filter::Running).1, [tasks[2].id, tasks[5].id]);
        assert_eq!(snapshot(Filter::All).1.len(), 5);
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[1].activity.waiting, 2);
        assert_eq!(rows[2].activity.running, 2);
        assert_eq!(rows[3].activity.waiting, 1);
        assert_eq!(rows[4].filter, Filter::Project(projects[0].id));
        assert_eq!(rows[4].activity.unread, 1);
        assert_eq!(rows[5].activity.running, 2);
    }
}
