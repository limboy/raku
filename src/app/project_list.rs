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
    /// Tasks parked on their subagents or background work; their session
    /// rows show the hourglass rather than the running spinner.
    background: usize,
    waiting: usize,
    unread: usize,
    processes: usize,
}

pub(super) struct ProjectRow {
    filter: Filter,
    name: SharedString,
    pinned: bool,
    activity: Activity,
}

pub(super) struct Navigation {
    pub(super) slide: render::ProjectSlide,
    pub(super) global: Option<Filter>,
    pub(super) positions: HashMap<Uuid, ListOffset>,
    pub(super) history_offsets: RefCell<HashMap<Filter, ListOffset>>,
    pub(super) names: RefCell<HashMap<Uuid, SharedString>>,
    pub(super) projectless_root: Option<PathBuf>,
    pub(super) signals: RefCell<Rc<TaskSignals>>,
    rows: RefCell<Rc<Vec<ProjectRow>>>,
    list: ListState,
    scrollbar: Rc<ScrollbarState>,
    focus: FocusHandle,
    projects_group: FocusHandle,
    pub(super) projects_toggle: FocusHandle,
    pub(super) cursor: Cell<Option<Filter>>,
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
        focused_row: Option<Filter>,
        menu_open: bool,
        theme: Theme,
    ) -> Stateful<Div> {
        let filter = self.filter;
        let glyph = match filter {
            Filter::All => "icons/ant/messages.svg",
            Filter::Favorites => "icons/star.svg",
            Filter::Automations => "icons/ant/alarm-clock.svg",
            Filter::NoProject => "icons/folder-dashed.svg",
            Filter::Project(_) => "icons/folder.svg",
        };
        let mut item = div()
            .id(("project-list-row", index))
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(6.))
            .border_1()
            .border_color(gpui::transparent_black())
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
            .when(selected != filter && menu_open, |el| {
                el.bg(theme.sidebar_item_background)
            })
            .when(selected != filter && !menu_open, |el| {
                el.hover(|style| style.bg(theme.sidebar_item_hover))
                    .when(focused_row == Some(filter), |el| {
                        el.bg(theme.sidebar_item_hover)
                    })
            })
            .when(focused_row == Some(filter), |el| {
                el.border_color(theme.focus_ring())
            })
            .child(icon(
                glyph,
                15.,
                if selected == filter {
                    theme.text
                } else {
                    theme.text_secondary
                },
            ))
            .child(div().min_w_0().flex_1().truncate().child(self.name.clone()))
            .when(self.pinned, |el| {
                el.child(icon("icons/pin.svg", 12., theme.text_tertiary))
            });
        if self.activity.waiting > 0 {
            item = item.child(
                div()
                    .id(("sidebar.needs_input", index))
                    .flex()
                    .items_center()
                    .flex_none()
                    .tooltip(Tooltip::text(tr!("sidebar.needs_input")))
                    .child(icon(
                        "icons/alert-bold.svg",
                        12.0,
                        status_color(&theme, SessionStatus::Waiting),
                    )),
            );
        }
        if self.activity.running > 0 {
            item = item.child(
                div()
                    .id(("sidebar.running", index))
                    .flex()
                    .items_center()
                    .flex_none()
                    .tooltip(Tooltip::text(tr!("sidebar.running")))
                    .child(motion::spin_slow(icon(
                        "icons/loader-circle-bold.svg",
                        12.0,
                        status_color(&theme, SessionStatus::Working),
                    ))),
            );
        }
        // Like the project picker, a running task outranks a parked one.
        if self.activity.running == 0 && self.activity.background > 0 {
            item = item.child(
                div()
                    .id(("sidebar.background", index))
                    .flex()
                    .items_center()
                    .flex_none()
                    .tooltip(Tooltip::text(tr!("sidebar.background")))
                    .child(icon(
                        "icons/hourglass-bold.svg",
                        12.0,
                        status_color(&theme, SessionStatus::Background),
                    )),
            );
        }
        if self.activity.processes > 0 {
            item = item.child(sidebar::process_indicator(
                ("project-background-process", index),
                self.activity.processes,
                &theme,
            ));
        }
        if self.activity.unread > 0 {
            item = item.child(
                div()
                    .size(px(12.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(px(6.)).rounded_full().bg(theme.accent)),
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
            positions: HashMap::new(),
            history_offsets: RefCell::default(),
            names: RefCell::default(),
            projectless_root: crate::projectless::workspace_root(),
            signals: RefCell::default(),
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

fn project_width(viewport: f32, preference: Option<bool>, right_panel: bool) -> f32 {
    if preference == Some(false) {
        return 0.;
    }
    if right_panel {
        // Narrow Projects only as needed to fit the other three columns.
        return PROJECTS_WIDTH.min(
            (viewport - MAIN_PANEL_MIN_WIDTH - RIGHT_PANEL_MIN_WIDTH - SIDEBAR_MIN_WIDTH).max(0.),
        );
    }
    PROJECTS_WIDTH
}

#[derive(Default)]
pub(super) struct TaskSignals {
    pub(super) waiting: HashSet<Uuid>,
    pub(super) live: HashSet<Uuid>,
    /// Busy tasks whose session row shows the hourglass.
    pub(super) background: HashSet<Uuid>,
    pub(super) automation_running: HashSet<Uuid>,
    pub(super) finished: HashSet<Uuid>,
    pub(super) detached_processes: HashMap<Uuid, usize>,
}

pub(super) fn resolve_session_indicator_status(
    session: &AgentSession,
    signals: &TaskSignals,
) -> SessionStatus {
    if session.status == SessionStatus::Waiting || signals.waiting.contains(&session.id) {
        return SessionStatus::Waiting;
    }
    if signals.background.contains(&session.id) {
        return SessionStatus::Background;
    }
    if matches!(
        session.status,
        SessionStatus::Connecting | SessionStatus::Working
    ) {
        return session.status;
    }
    if session.active_compaction.is_some() || signals.live.contains(&session.id) {
        return SessionStatus::Working;
    }
    session.status
}

#[allow(clippy::too_many_arguments)]
fn collect_task_signals(
    sessions: &[AgentSession],
    approval_owners: impl IntoIterator<Item = Uuid>,
    pending_subagent_parents: impl IntoIterator<Item = Uuid>,
    blocking_subagent_parent: impl Fn(Uuid) -> bool,
    foreground_subagent: impl Fn(Uuid) -> bool,
    detached_parking_work: impl Fn(Uuid) -> bool,
    detached_process_count: impl Fn(Uuid) -> usize,
    finished: HashSet<Uuid>,
) -> TaskSignals {
    let mut waiting: HashSet<Uuid> = approval_owners.into_iter().collect();
    let mut child_working = HashSet::new();
    let mut child_background: HashSet<Uuid> = pending_subagent_parents.into_iter().collect();
    let mut detached_processes = HashMap::new();

    for session in sessions {
        let owner_id = session.parent_session().unwrap_or(session.id);
        let processes = detached_process_count(session.id);
        if processes > 0 {
            *detached_processes.entry(owner_id).or_insert(0) += processes;
        }
        if detached_parking_work(session.id) {
            child_background.insert(owner_id);
        }
        if session.is_child() {
            if session.status == SessionStatus::Waiting {
                waiting.insert(owner_id);
            } else if session.is_busy() {
                if session.is_subagent() || session.status == SessionStatus::Background {
                    child_background.insert(owner_id);
                } else {
                    child_working.insert(owner_id);
                }
            }
        }
    }

    let mut background = HashSet::new();
    for task in sessions {
        if !task.is_listed_task() {
            continue;
        }
        if task.status == SessionStatus::Waiting
            || waiting.contains(&task.id)
            || child_working.contains(&task.id)
            || task.active_compaction.is_some()
        {
            continue;
        }
        let is_background = task.status == SessionStatus::Background
            || (task.status == SessionStatus::Working
                && (blocking_subagent_parent(task.id) || foreground_subagent(task.id)))
            || (matches!(task.status, SessionStatus::Idle | SessionStatus::Failed)
                && child_background.contains(&task.id));
        if is_background {
            background.insert(task.id);
        }
    }

    TaskSignals {
        waiting,
        live: child_working,
        background,
        automation_running: HashSet::new(),
        finished,
        detached_processes,
    }
}

struct SortableProjectRow {
    row: ProjectRow,
    created_at: u64,
    last_updated: u64,
    name_lower: String,
    position: usize,
}

/// Classify tasks once for both columns. A hidden child's permission request
/// belongs to the task that can answer it and takes priority over running.
pub(super) fn project_snapshot<'a>(
    sessions: &'a [AgentSession],
    projects: &[Project],
    removed: &HashSet<Uuid>,
    pinned: &HashSet<Uuid>,
    root: Option<&Path>,
    filter: Filter,
    favorites: &HashSet<Uuid>,
    signals: &TaskSignals,
    sort_by: ProjectSortBy,
    sort_direction: ProjectSortDirection,
) -> (Vec<ProjectRow>, Vec<&'a AgentSession>) {
    let mut project_entries = vec![];
    let mut by_project = HashMap::new();
    for (position, project) in projects.iter().enumerate() {
        if sidebar::sidebar_project_is_projectless(project, root) {
            by_project.insert(project.id, Filter::NoProject);
        } else if !removed.contains(&project.id) {
            let key = Filter::Project(project.id);
            by_project.insert(project.id, key);
            project_entries.push(SortableProjectRow {
                row: ProjectRow {
                    filter: key,
                    name: project.name.clone().into(),
                    pinned: pinned.contains(&project.id),
                    activity: Activity::default(),
                },
                created_at: project.created_at,
                last_updated: project.created_at,
                name_lower: project.name.to_lowercase(),
                position,
            });
        }
    }
    let mut counts = HashMap::<Filter, Activity>::new();
    let mut latest_updated = HashMap::<Uuid, u64>::new();
    let mut members = Vec::new();
    for task in sessions {
        if !task.is_listed_task() {
            continue;
        }
        let favorite = filter == Filter::Favorites && favorites.contains(&task.id);
        if task.is_automation() {
            let activity = counts.entry(Filter::Automations).or_default();
            if task.status == SessionStatus::Waiting || signals.waiting.contains(&task.id) {
                activity.waiting += 1;
            } else if signals.background.contains(&task.id) {
                activity.background += 1;
            } else if task.is_busy()
                || signals.live.contains(&task.id)
                || signals.automation_running.contains(&task.id)
            {
                activity.running += 1;
            } else if signals.finished.contains(&task.id) {
                activity.unread += 1;
            }
            if filter == Filter::Automations || favorite {
                members.push(task);
            }
            continue;
        }
        let Some(key) = by_project.get(&task.project_id) else {
            continue;
        };
        let timestamp = sidebar::sidebar_session_timestamp(task);
        latest_updated
            .entry(task.project_id)
            .and_modify(|current| *current = (*current).max(timestamp))
            .or_insert(timestamp);
        let activity = counts.entry(*key).or_default();
        if task.status == SessionStatus::Waiting || signals.waiting.contains(&task.id) {
            activity.waiting += 1;
        } else if signals.background.contains(&task.id) {
            activity.background += 1;
        } else if task.is_busy() || signals.live.contains(&task.id) {
            activity.running += 1;
        } else if signals.finished.contains(&task.id) {
            activity.unread += 1;
        }
        // Match the session row. An idle or failed task can have a
        // long-lived shell process without showing a busy indicator.
        let busy_indicator = task.is_busy()
            || signals.waiting.contains(&task.id)
            || signals.background.contains(&task.id)
            || signals.live.contains(&task.id);
        if !busy_indicator {
            activity.processes += signals
                .detached_processes
                .get(&task.id)
                .copied()
                .unwrap_or(0);
        }
        if filter == Filter::All || filter == *key || favorite {
            members.push(task);
        }
    }
    for entry in &mut project_entries {
        if let Filter::Project(id) = entry.row.filter {
            entry.row.activity = counts.remove(&entry.row.filter).unwrap_or_default();
            entry.last_updated = entry
                .last_updated
                .max(latest_updated.get(&id).copied().unwrap_or(0));
        }
    }
    project_entries.sort_by(|a, b| {
        let ordering = match sort_by {
            ProjectSortBy::LastUpdated => a
                .last_updated
                .cmp(&b.last_updated)
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.position.cmp(&b.position)),
            ProjectSortBy::DateCreated => a
                .created_at
                .cmp(&b.created_at)
                .then_with(|| a.position.cmp(&b.position)),
            ProjectSortBy::Name => a
                .name_lower
                .cmp(&b.name_lower)
                .then_with(|| a.row.name.cmp(&b.row.name))
                .then_with(|| a.position.cmp(&b.position)),
        };
        let ordering = match sort_direction {
            ProjectSortDirection::Ascending => ordering,
            ProjectSortDirection::Descending => ordering.reverse(),
        };
        // Pins lead in either direction; the chosen sort applies within each group.
        b.row.pinned.cmp(&a.row.pinned).then(ordering)
    });
    let mut visible = vec![
        ProjectRow {
            filter: Filter::All,
            name: tr!("sidebar.all_sessions").into(),
            pinned: false,
            activity: Activity::default(),
        },
        ProjectRow {
            filter: Filter::NoProject,
            name: tr!("project.no_project_name").into(),
            pinned: false,
            activity: counts.remove(&Filter::NoProject).unwrap_or_default(),
        },
        ProjectRow {
            filter: Filter::Favorites,
            name: tr!("sidebar.favorites").into(),
            pinned: false,
            activity: Activity::default(),
        },
        ProjectRow {
            filter: Filter::Automations,
            name: tr!("automation.title").into(),
            pinned: false,
            activity: counts.remove(&Filter::Automations).unwrap_or_default(),
        },
    ];
    visible.extend(project_entries.into_iter().map(|entry| entry.row));
    (visible, members)
}

fn project_target(
    filter: Filter,
    projects: &[Project],
    removed: &HashSet<Uuid>,
    sessions: &[AgentSession],
    root: Option<&Path>,
    favorites: &HashSet<Uuid>,
    visited: &[Uuid],
) -> Option<Uuid> {
    if filter == Filter::Favorites && favorites.is_empty() {
        return None;
    }
    let mut candidates = HashSet::new();
    let mut latest = None;
    let projectless: HashSet<_> = projects
        .iter()
        .filter(|project| {
            filter == Filter::NoProject && sidebar::sidebar_project_is_projectless(project, root)
        })
        .map(|project| project.id)
        .collect();
    let visible_projects: HashSet<_> = projects
        .iter()
        .filter(|project| {
            filter.is_cross_project_history()
                && (sidebar::sidebar_project_is_projectless(project, root)
                    || !removed.contains(&project.id))
        })
        .map(|project| project.id)
        .collect();
    for task in sessions {
        if task.is_child() {
            continue;
        }
        let matches = match filter {
            Filter::Automations => task.is_automation(),
            Filter::Favorites => {
                task.is_listed_task()
                    && favorites.contains(&task.id)
                    && (task.is_automation() || visible_projects.contains(&task.project_id))
            }
            Filter::All => !task.is_automation() && visible_projects.contains(&task.project_id),
            Filter::Project(id) => !task.is_automation() && task.project_id == id,
            Filter::NoProject => !task.is_automation() && projectless.contains(&task.project_id),
        };
        if !matches {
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

fn project_context_menu_items(
    project_id: Uuid,
    pinned: bool,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let pin_raku = raku.clone();
    let reveal_raku = raku.clone();
    let copy_raku = raku.clone();
    vec![
        MenuItem::new(
            if pinned {
                tr!("session.unpin")
            } else {
                tr!("session.pin")
            },
            move |_, cx| {
                let _ = pin_raku.update(cx, |raku, cx| raku.toggle_project_pin(project_id, cx));
            },
        ),
        MenuItem::Separator,
        MenuItem::new(crate::platform::reveal_label(), move |_, cx| {
            let _ = reveal_raku.update(cx, |raku, cx| {
                if let Some(path) = raku.project_path(project_id) {
                    crate::platform::reveal_in_file_manager(path, cx);
                }
            });
        }),
        MenuItem::new(tr!("skills.copy_path"), move |_, cx| {
            let _ = copy_raku.update(cx, |raku, cx| raku.copy_project_path(project_id, cx));
        }),
        MenuItem::Separator,
        MenuItem::new(tr!("common.remove"), move |_, cx| {
            let _ = raku.update(cx, |raku, cx| raku.remove_project(project_id, cx));
        })
        .destructive(),
    ]
}

fn project_sort_menu_items(
    sort_by: ProjectSortBy,
    direction: ProjectSortDirection,
    weak: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let by_updated = weak.clone();
    let by_created = weak.clone();
    let by_name = weak.clone();
    let desc = weak.clone();
    let asc = weak;
    vec![
        MenuItem::new(tr!("sidebar.sort_last_updated"), move |_, cx| {
            let _ = by_updated.update(cx, |this, cx| {
                this.set_project_sort_by(ProjectSortBy::LastUpdated, cx);
            });
        })
        .selected(sort_by == ProjectSortBy::LastUpdated),
        MenuItem::new(tr!("sidebar.sort_date_created"), move |_, cx| {
            let _ = by_created.update(cx, |this, cx| {
                this.set_project_sort_by(ProjectSortBy::DateCreated, cx);
            });
        })
        .selected(sort_by == ProjectSortBy::DateCreated),
        MenuItem::new(tr!("sidebar.sort_name"), move |_, cx| {
            let _ = by_name.update(cx, |this, cx| {
                this.set_project_sort_by(ProjectSortBy::Name, cx);
            });
        })
        .selected(sort_by == ProjectSortBy::Name),
        MenuItem::Separator,
        MenuItem::new(tr!("sidebar.sort_descending"), move |_, cx| {
            let _ = desc.update(cx, |this, cx| {
                this.set_project_sort_direction(ProjectSortDirection::Descending, cx);
            });
        })
        .selected(direction == ProjectSortDirection::Descending),
        MenuItem::new(tr!("sidebar.sort_ascending"), move |_, cx| {
            let _ = asc.update(cx, |this, cx| {
                this.set_project_sort_direction(ProjectSortDirection::Ascending, cx);
            });
        })
        .selected(direction == ProjectSortDirection::Ascending),
    ]
}

impl Raku {
    fn toggle_project_pin(&mut self, project_id: Uuid, cx: &mut Context<Self>) {
        if !self.state.pinned_project_ids.remove(&project_id) {
            self.state.pinned_project_ids.insert(project_id);
        }
        self.save();
        cx.notify();
    }

    fn project_path(&self, project_id: Uuid) -> Option<&Path> {
        self.state
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .map(|project| project.path.as_path())
    }

    fn copy_project_path(&mut self, project_id: Uuid, cx: &mut Context<Self>) {
        let Some(path) = self.project_path(project_id) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(path.display().to_string()));
        self.show_success_toast(tr!("skills.path_copied"));
        cx.notify();
    }

    fn set_project_sort_by(&mut self, sort_by: ProjectSortBy, cx: &mut Context<Self>) {
        if self.state.project_sort_by == sort_by {
            return;
        }
        self.state.project_sort_by = sort_by;
        self.navigation.cursor.set(None);
        self.save();
        cx.notify();
    }

    fn set_project_sort_direction(
        &mut self,
        direction: ProjectSortDirection,
        cx: &mut Context<Self>,
    ) {
        if self.state.project_sort_direction == direction {
            return;
        }
        self.state.project_sort_direction = direction;
        self.navigation.cursor.set(None);
        self.save();
        cx.notify();
    }

    pub(super) fn projects_target_width(&self, window: &Window) -> f32 {
        project_width(
            f32::from(window.viewport_size().width),
            self.state.projects_visible,
            self.right_panel_visible || self.right_panel_slide.is_some(),
        )
    }

    pub(super) fn toggle_projects_action(
        &mut self,
        _: &ToggleProjects,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let show = self.state.projects_visible == Some(false);
        if !show {
            if self.navigation.projects_group.contains_focused(window, cx) {
                window.focus(&self.navigation.projects_toggle, cx);
            }
            let open_project_menus: Vec<_> = self
                .menus
                .borrow()
                .iter()
                .filter(|(id, menu)| id.starts_with("project-") && menu.is_open())
                .map(|(_, menu)| menu.clone())
                .collect();
            for menu in open_project_menus {
                menu.close(window, cx);
            }
        }
        self.state.projects_visible = Some(show);
        self.persist_panel_layout();
        cx.notify();
    }

    pub(super) fn remember_transcript_position(&mut self) {
        self.harvest_transcript_row_heights();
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
            Filter::All | Filter::Favorites | Filter::Automations => Some(filter),
            _ => None,
        };
        if filter == Filter::All
            && self
                .selected_session()
                .is_some_and(|session| !session.is_automation())
        {
            if let Some(id) = self.state.selected_session {
                self.reveal_sidebar_session(id);
            }
            cx.notify();
            return;
        }
        let target = project_target(
            filter,
            &self.state.projects,
            &self.state.removed_project_ids,
            &self.state.sessions,
            self.navigation.projectless_root.as_deref(),
            &self.state.favorite_session_ids,
            self.task_switcher.visit_order(),
        );
        cx.notify();
        if let Some(id) = target {
            if self.state.selected_session != Some(id) {
                self.select_session(id, cx);
            } else {
                self.reveal_sidebar_session(id);
            }
            return;
        }
        match filter {
            Filter::All | Filter::Favorites | Filter::Automations => {
                self.remember_transcript_position();
                self.capture_and_save_current_composer_draft(cx);
                self.store_selected_right_panel_state(cx);
                self.state.selected_session = None;
                self.state.selected_project = None;
                self.reset_visible_state();
            }
            Filter::Project(id) => self.create_session_for(id, cx),
            Filter::NoProject => self.create_projectless_session(cx),
        }
    }

    fn build_task_signals(&self) -> TaskSignals {
        let approval_owners = self
            .runtimes
            .iter()
            .filter(|(_, runtime)| !runtime.pending_approvals.is_empty())
            .filter_map(|(id, _)| self.approval_owner_of(*id));
        let mut signals = collect_task_signals(
            &self.state.sessions,
            approval_owners,
            self.live_subagent_parents(),
            |id| self.has_blocking_subagent_calls(id),
            |id| {
                self.background_work
                    .get(&id)
                    .is_some_and(BackgroundWorkRegistry::has_live_foreground_subagent)
            },
            |id| {
                self.background_work
                    .get(&id)
                    .is_some_and(BackgroundWorkRegistry::has_live_parking_work)
            },
            |id| {
                self.background_work
                    .get(&id)
                    .map_or(0, BackgroundWorkRegistry::live_detached_process_count)
            },
            self.finished_session_ids.clone(),
        );
        signals.automation_running = self.automation_checks.in_flight.keys().copied().collect();
        signals
    }

    /// Rebuild only on a sidebar snapshot miss. Return membership for the
    /// selected history so its list and the badges agree on child approvals.
    pub(super) fn refresh_project_rows(&self, filter: Filter) -> Vec<&AgentSession> {
        let signals = Rc::new(self.build_task_signals());
        let (rows, members) = project_snapshot(
            &self.state.sessions,
            &self.state.projects,
            &self.state.removed_project_ids,
            &self.state.pinned_project_ids,
            self.navigation.projectless_root.as_deref(),
            filter,
            &self.state.favorite_session_ids,
            &signals,
            self.state.project_sort_by,
            self.state.project_sort_direction,
        );
        let mut names = self.navigation.names.borrow_mut();
        names.clear();
        if filter.names_projects() {
            // A scheduled task stays listed when its project is removed.
            names.extend(
                self.state
                    .projects
                    .iter()
                    .filter(|project| !project.is_projectless())
                    .map(|project| (project.id, project.display_name().into())),
            );
            names.extend(rows.iter().filter_map(|row| match row.filter {
                Filter::Project(id) => Some((id, row.name.clone())),
                _ => None,
            }));
        }
        *self.navigation.signals.borrow_mut() = signals;
        *self.navigation.rows.borrow_mut() = Rc::new(rows);
        members
    }

    fn project_list_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.navigation.focus.is_focused(window) {
            return;
        }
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
            "f10" if event.keystroke.modifiers.shift => {
                if let Filter::Project(project_id) = rows[index].filter {
                    let menu = self
                        .menus
                        .borrow()
                        .get(format!("project-{project_id}").as_str())
                        .cloned();
                    if let Some(menu) = menu {
                        menu.open_context_menu(window, cx);
                    }
                    cx.stop_propagation();
                }
                return;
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
        let focused_row = (nav.focus.is_focused(window) && window.last_input_was_keyboard())
            .then(|| nav.cursor.get().unwrap_or(selected));
        let weak = cx.entity().downgrade();
        let menu_weak = weak.clone();
        // The sidebar is a cached pane, so toggling the sort menu needs a
        // notify to refresh its trigger state and deferred card.
        let sort_menu = self.menu_handle_with("project-list-sort", cx, move |_, window, cx| {
            let menu_weak = menu_weak.clone();
            window.defer(cx, move |_, cx| {
                menu_weak.update(cx, |_, cx| cx.notify()).ok();
            });
        });
        let sort_open = sort_menu.is_open();
        let sort_by = self.state.project_sort_by;
        let sort_direction = self.state.project_sort_direction;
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
                    .on_key_down(cx.listener(Self::project_list_key))
                    .child(bounce(
                        &nav.list,
                        &nav.scrollbar,
                        list(nav.list.clone(), move |index, _window, cx| {
                            let Some(row) = rows.get(index) else {
                                return div().into_any_element();
                            };
                            let filter = row.filter;
                            let pinned = row.pinned;
                            let project_menu = match filter {
                                Filter::Project(project_id) => weak.upgrade().map(|entity| {
                                    let toggled = weak.clone();
                                    entity.update(cx, |this, cx| {
                                        this.menu_handle_with(
                                            format!("project-{project_id}"),
                                            cx,
                                            move |_, window, cx| {
                                                let toggled = toggled.clone();
                                                window.defer(cx, move |_, cx| {
                                                    toggled.update(cx, |_, cx| cx.notify()).ok();
                                                });
                                            },
                                        )
                                    })
                                }),
                                Filter::All
                                | Filter::Favorites
                                | Filter::Automations
                                | Filter::NoProject => None,
                            };
                            let menu_open = project_menu
                                .as_ref()
                                .is_some_and(ContextMenuHandle::is_open);
                            let item = row.render(index, selected, focused_row, menu_open, theme);
                            let click_weak = weak.clone();
                            let item = item.on_click(move |_, window, cx| {
                                let _ = click_weak.update(cx, |this, cx| {
                                    if this.navigation.focus.is_focused(window) {
                                        window.blur();
                                    }
                                    this.browse_project(filter, cx);
                                });
                            });
                            let item = match (filter, project_menu) {
                                (Filter::Project(project_id), Some(menu)) => {
                                    let menu_weak = weak.clone();
                                    context_menu(
                                        div().w_full().child(item),
                                        SharedString::from(format!("project-menu-{project_id}")),
                                        &menu,
                                        move |_| {
                                            project_context_menu_items(
                                                project_id,
                                                pinned,
                                                menu_weak.clone(),
                                            )
                                        },
                                    )
                                }
                                _ => item.into_any_element(),
                            };
                            let sort_menu = sort_menu.clone();
                            let menu_weak = weak.clone();
                            // "Scheduled" closes the pinned views; the
                            // "Projects" heading and its sort control follow
                            // it, so only sortable projects sit beneath the
                            // heading and it still shows with no projects.
                            div()
                                .w_full()
                                .pb(px(ROW_GAP))
                                .child(item)
                                .when(filter == Filter::Automations, move |row| {
                                    row.child(
                                        div()
                                            .mt(px(6.))
                                            .pl(px(7.))
                                            .pr(px(2.))
                                            .h(px(34.))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_size(sp(12.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_secondary)
                                                    .child(tr!("sidebar.projects")),
                                            )
                                            .child(dropdown_menu(
                                                div()
                                                    .id("project-list-sort-button")
                                                    .role(gpui::Role::Button)
                                                    .aria_label(tr!("sidebar.sort_projects"))
                                                    .size(px(24.))
                                                    .flex_none()
                                                    .rounded(px(6.))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .cursor_default()
                                                    .focus_ring(theme)
                                                    .when(sort_open, |el| {
                                                        el.bg(theme.sidebar_item_hover)
                                                    })
                                                    .hover(|style| {
                                                        style.bg(theme.sidebar_item_hover)
                                                    })
                                                    .active(|style| {
                                                        style.bg(theme.sidebar_item_background)
                                                    })
                                                    .when(!sort_open, |el| {
                                                        el.tooltip(Tooltip::text(tr!(
                                                            "sidebar.sort_projects"
                                                        )))
                                                    })
                                                    .child(icon(
                                                        "icons/ant/arrows-up-down.svg",
                                                        14.,
                                                        if sort_open {
                                                            theme.text
                                                        } else {
                                                            theme.text_secondary
                                                        },
                                                    )),
                                                "project-list-sort-menu",
                                                &sort_menu,
                                                MenuAlign::BelowLeft,
                                                move |_| {
                                                    project_sort_menu_items(
                                                        sort_by,
                                                        sort_direction,
                                                        menu_weak.clone(),
                                                    )
                                                },
                                            )),
                                    )
                                })
                                .into_any_element()
                        })
                        .size_full(),
                    ))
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
        let (id, glyph, title, shortcut) = match action {
            SidebarAction::Search => (
                "sidebar-search",
                "icons/search.svg",
                tr!("sidebar.search"),
                "⌘K",
            ),
            SidebarAction::AddProject => (
                "project-add",
                "icons/ant/folder-plus.svg",
                tr!("project.new_project"),
                "⌘O",
            ),
            SidebarAction::Settings => (
                "project-settings",
                "icons/ant/settings.svg",
                tr!("menu.settings"),
                "⌘,",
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
            .role(gpui::Role::Button)
            .aria_label(title.clone())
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
            .focus_ring(theme)
            .hover(|style| style.bg(theme.sidebar_item_hover))
            .child(icon(glyph, 16., theme.text_secondary))
            .child(div().flex_1().min_w_0().truncate().child(title))
            .child(
                div()
                    .flex_none()
                    .w(sp(22.))
                    .text_left()
                    .text_size(sp(11.5))
                    .child(shortcut),
            )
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
    fn projects_stay_visible_until_manually_hidden() {
        for viewport in [980., 1080., 1380., 1920.] {
            for preference in [None, Some(true), Some(false)] {
                let visible = preference != Some(false);
                assert_eq!(
                    project_width(viewport, preference, false),
                    if visible { PROJECTS_WIDTH } else { 0. }
                );
                let projects = project_width(viewport, preference, true);
                assert_eq!(projects > 0., visible);
                if viewport >= 1080. && visible {
                    assert_eq!(projects, PROJECTS_WIDTH);
                }
                let (history, right) =
                    fitted_panel_widths(viewport - projects, true, true, 420., 820.);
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
                &HashSet::new(),
                &tasks,
                None,
                &HashSet::new(),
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
                &HashSet::new(),
                &tasks,
                None,
                &HashSet::new(),
                &[]
            ),
            None
        );
    }

    #[test]
    fn favorites_open_and_clear_without_moving_or_deleting_the_session() {
        let project = Project::from_path(PathBuf::from("/work/project"));
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        session.push_message(MessageRole::User, "test");
        let id = session.id;
        let sessions = [
            session.list_projection(),
            AgentSession::new(project.id, ProviderKind::Codex),
        ];
        let projects = [project];
        let mut favorites = HashSet::new();
        let target = |favorites: &HashSet<Uuid>| {
            project_target(
                Filter::Favorites,
                &projects,
                &HashSet::new(),
                &sessions,
                None,
                favorites,
                &[id],
            )
        };
        assert!(!sidebar::toggle_listed_session(
            &sessions,
            &mut favorites,
            sessions[1].id
        ));
        assert!(!sidebar::toggle_listed_session(
            &sessions,
            &mut favorites,
            Uuid::new_v4()
        ));
        assert!(favorites.is_empty());
        assert!(sidebar::toggle_listed_session(
            &sessions,
            &mut favorites,
            id
        ));
        assert_eq!(target(&favorites), Some(id));
        assert!(sidebar::toggle_listed_session(
            &sessions,
            &mut favorites,
            id
        ));
        assert_eq!(target(&favorites), None);
        assert!(!sessions[0].detail_loaded);
    }

    #[test]
    fn project_rows_count_visible_tasks_and_prioritize_input_over_work() {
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
            background: HashSet::from([tasks[2].id]),
            finished: HashSet::from([tasks[1].id]),
            ..TaskSignals::default()
        };
        let favorites = HashSet::from([tasks[0].id, tasks[3].id, tasks[4].id, tasks[6].id]);
        let snapshot = |filter| {
            let (rows, members) = project_snapshot(
                &tasks,
                &projects,
                &HashSet::from([projects[2].id]),
                &HashSet::new(),
                Some(Path::new("/work/loose")),
                filter,
                &favorites,
                &signals,
                ProjectSortBy::default(),
                ProjectSortDirection::default(),
            );
            (rows, members.iter().map(|task| task.id).collect::<Vec<_>>())
        };
        let (rows, all) = snapshot(Filter::All);
        assert_eq!(all.len(), 5);
        // Hidden projects and unsent drafts stay out of both the list and selection.
        assert_eq!(snapshot(Filter::Favorites).1, [tasks[0].id, tasks[4].id]);
        assert_eq!(
            project_target(
                Filter::Favorites,
                &projects,
                &HashSet::from([projects[2].id]),
                &tasks,
                Some(Path::new("/work/loose")),
                &favorites,
                &[
                    tasks[3].id,
                    tasks[6].id,
                    tasks[1].id,
                    tasks[4].id,
                    tasks[0].id
                ]
            ),
            Some(tasks[4].id)
        );
        assert_eq!(
            snapshot(Filter::Project(projects[1].id)).1,
            [tasks[2].id, tasks[5].id]
        );
        assert_eq!(snapshot(Filter::NoProject).1, [tasks[4].id]);
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[1].filter, Filter::NoProject);
        assert_eq!(rows[1].activity.waiting, 1);
        assert_eq!(rows[2].filter, Filter::Favorites);
        assert_eq!(rows[3].filter, Filter::Automations);
        let first_row = rows
            .iter()
            .find(|row| row.filter == Filter::Project(projects[0].id))
            .expect("first project row");
        let second_row = rows
            .iter()
            .find(|row| row.filter == Filter::Project(projects[1].id))
            .expect("second project row");
        assert_eq!(first_row.activity.waiting, 1);
        assert_eq!(first_row.activity.unread, 1);
        // A parked task counts as background, not running, as its row shows.
        assert_eq!(second_row.activity.running, 1);
        assert_eq!(second_row.activity.background, 1);
    }

    #[test]
    fn project_process_badges_follow_idle_sessions_across_filters_and_stop_on_exit() {
        let projects = ["first", "second", "loose/task"]
            .map(|name| Project::from_path(Path::new("/work").join(name)));
        let task = |index: usize, status| {
            let mut task = AgentSession::new(projects[index].id, ProviderKind::Codex);
            task.push_message(MessageRole::User, "test");
            task.status = status;
            task
        };
        let tasks = [
            task(0, SessionStatus::Idle),
            task(0, SessionStatus::Idle),
            task(1, SessionStatus::Working),
            task(1, SessionStatus::Idle),
            task(2, SessionStatus::Idle),
        ];
        let mut signals = TaskSignals {
            live: HashSet::from([tasks[3].id]),
            finished: HashSet::from([tasks[0].id]),
            detached_processes: tasks.iter().map(|task| (task.id, 1)).collect(),
            ..TaskSignals::default()
        };
        signals.detached_processes.insert(tasks[0].id, 2);
        let snapshot = |signals: &TaskSignals| {
            project_snapshot(
                &tasks,
                &projects,
                &HashSet::new(),
                &HashSet::new(),
                Some(Path::new("/work/loose")),
                Filter::Project(projects[1].id),
                &HashSet::new(),
                signals,
                ProjectSortBy::default(),
                ProjectSortDirection::default(),
            )
            .0
            .into_iter()
            .map(|row| (row.filter, row.activity))
            .collect::<HashMap<_, _>>()
        };
        let first = Filter::Project(projects[0].id);
        let rows = snapshot(&signals);
        assert_eq!(rows[&first].processes, 3);
        assert_eq!(rows[&first].unread, 1);
        assert_eq!(rows[&first].running, 0);
        assert_eq!(rows[&Filter::Project(projects[1].id)].processes, 0);
        assert_eq!(rows[&Filter::NoProject].processes, 1);
        assert_eq!(rows[&Filter::All].processes, 0);

        signals.detached_processes.clear();
        assert_eq!(snapshot(&signals)[&first].processes, 0);
    }

    #[test]
    fn automations_are_isolated_from_all_and_no_project_filters() {
        use crate::model::{
            AutomationAccessMode, AutomationDeliveryMode, AutomationSchedule, SessionAutomation,
        };

        let projectless = Project::from_path(PathBuf::from("/work/loose/auto1"));
        let regular_projectless = Project::from_path(PathBuf::from("/work/loose/chat1"));
        let projects = [projectless.clone(), regular_projectless.clone()];

        let mut auto_running = AgentSession::new(projectless.id, ProviderKind::Codex);
        auto_running.created_at = 100;
        auto_running.automation = Some(SessionAutomation::new(
            "Daily digest".into(),
            AutomationSchedule::Daily { hour: 9, minute: 0 },
            AutomationDeliveryMode::Always,
            ProviderKind::Codex,
            None,
            None,
            AutomationAccessMode::ReadOnly,
            100,
        ));

        let mut auto_unread = AgentSession::new(projectless.id, ProviderKind::Codex);
        auto_unread.created_at = 200;
        auto_unread.automation = Some(SessionAutomation::new(
            "Watch release".into(),
            AutomationSchedule::EveryMinutes { minutes: 30 },
            AutomationDeliveryMode::OnlyWhenChanged,
            ProviderKind::Codex,
            None,
            None,
            AutomationAccessMode::ReadOnly,
            200,
        ));

        let mut normal_chat = AgentSession::new(regular_projectless.id, ProviderKind::Codex);
        normal_chat.push_message(MessageRole::User, "Hello");

        let sessions = [
            auto_running.clone(),
            auto_unread.clone(),
            normal_chat.clone(),
        ];
        let signals = TaskSignals {
            automation_running: HashSet::from([auto_running.id]),
            finished: HashSet::from([auto_unread.id]),
            ..TaskSignals::default()
        };

        let root = Some(Path::new("/work/loose"));
        let favorites = HashSet::from([auto_running.id]);
        let snapshot = |filter| {
            project_snapshot(
                &sessions,
                &projects,
                &HashSet::new(),
                &HashSet::new(),
                root,
                filter,
                &favorites,
                &signals,
                ProjectSortBy::default(),
                ProjectSortDirection::default(),
            )
        };

        let (rows, all_members) = snapshot(Filter::All);
        assert_eq!(
            all_members.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![normal_chat.id]
        );
        let (_, no_project_members) = snapshot(Filter::NoProject);
        assert_eq!(
            no_project_members.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![normal_chat.id]
        );
        let (_, favorite_members) = snapshot(Filter::Favorites);
        assert_eq!(
            favorite_members.iter().map(|s| s.id).collect::<Vec<_>>(),
            [auto_running.id]
        );
        let (_, auto_members) = snapshot(Filter::Automations);
        assert_eq!(
            auto_members.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![auto_running.id, auto_unread.id]
        );

        let auto_row = rows
            .iter()
            .find(|row| row.filter == Filter::Automations)
            .expect("automations row");
        assert_eq!(auto_row.activity.running, 1);
        assert_eq!(auto_row.activity.unread, 1);

        let no_project_row = rows
            .iter()
            .find(|row| row.filter == Filter::NoProject)
            .expect("no project row");
        assert_eq!(no_project_row.activity.running, 0);
        assert_eq!(no_project_row.activity.unread, 0);

        assert_eq!(
            project_target(
                Filter::All,
                &projects,
                &HashSet::new(),
                &sessions,
                root,
                &HashSet::new(),
                &[]
            ),
            Some(normal_chat.id)
        );
        assert_eq!(
            project_target(
                Filter::NoProject,
                &projects,
                &HashSet::new(),
                &sessions,
                root,
                &HashSet::new(),
                &[]
            ),
            Some(normal_chat.id)
        );
        assert_eq!(
            project_target(
                Filter::Automations,
                &projects,
                &HashSet::new(),
                &sessions,
                root,
                &HashSet::new(),
                &[]
            ),
            Some(auto_unread.id)
        );
    }

    #[test]
    fn projects_sort_by_last_updated_created_and_name_in_both_directions() {
        let mut projects = [
            ("beta", 300),
            ("Alpha", 100),
            ("gamma", 200),
            ("TieB", 400),
            ("TieA", 400),
        ]
        .map(|(name, created_at)| Project {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            path: PathBuf::from(format!("/work/{name}")),
            created_at,
        });
        // Give TieA and TieB identical created_at and no newer sessions so
        // position tie-breaking is exercised cleanly; also test LastUpdated
        // using listed sessions vs unstarted drafts vs project.created_at fallback.
        projects[0].created_at = 300; // beta: no listed tasks -> last_updated = 300
        projects[1].created_at = 100; // Alpha: listed task at 500 -> last_updated = 500
        projects[2].created_at = 200; // gamma: draft at 900 (ignored), listed task at 250 -> 250

        let mut alpha_task = AgentSession::new(projects[1].id, ProviderKind::Codex);
        alpha_task.push_message(MessageRole::User, "hi");
        alpha_task.created_at = 150;
        alpha_task.last_reply_at = Some(500);

        let mut gamma_listed = AgentSession::new(projects[2].id, ProviderKind::Codex);
        gamma_listed.push_message(MessageRole::User, "listed");
        gamma_listed.created_at = 250;

        let mut gamma_draft = AgentSession::new(projects[2].id, ProviderKind::Codex);
        gamma_draft.created_at = 900;

        let sessions = [alpha_task, gamma_listed, gamma_draft];
        let project_ids = |sort_by, direction| {
            let (rows, _) = project_snapshot(
                &sessions,
                &projects,
                &HashSet::new(),
                &HashSet::new(),
                None,
                Filter::All,
                &HashSet::new(),
                &TaskSignals::default(),
                sort_by,
                direction,
            );
            assert_eq!(rows[0].filter, Filter::All);
            assert_eq!(rows[1].filter, Filter::NoProject);
            assert_eq!(rows[2].filter, Filter::Favorites);
            assert_eq!(rows[3].filter, Filter::Automations);
            rows[4..]
                .iter()
                .map(|row| match row.filter {
                    Filter::Project(id) => id,
                    other => panic!("unexpected row filter {other:?}"),
                })
                .collect::<Vec<_>>()
        };

        let [beta, alpha, gamma, tie_b, tie_a] = projects.each_ref().map(|p| p.id);

        assert_eq!(
            project_ids(ProjectSortBy::LastUpdated, ProjectSortDirection::Descending),
            vec![alpha, tie_a, tie_b, beta, gamma]
        );
        assert_eq!(
            project_ids(ProjectSortBy::LastUpdated, ProjectSortDirection::Ascending),
            vec![gamma, beta, tie_b, tie_a, alpha]
        );
        assert_eq!(
            project_ids(ProjectSortBy::DateCreated, ProjectSortDirection::Descending),
            vec![tie_a, tie_b, beta, gamma, alpha]
        );
        assert_eq!(
            project_ids(ProjectSortBy::DateCreated, ProjectSortDirection::Ascending),
            vec![alpha, gamma, beta, tie_b, tie_a]
        );
        assert_eq!(
            project_ids(ProjectSortBy::Name, ProjectSortDirection::Ascending),
            vec![alpha, beta, gamma, tie_a, tie_b]
        );
        assert_eq!(
            project_ids(ProjectSortBy::Name, ProjectSortDirection::Descending),
            vec![tie_b, tie_a, gamma, beta, alpha]
        );
    }

    #[test]
    fn project_sort_menu_items_mark_active_field_and_direction() {
        let items = project_sort_menu_items(
            ProjectSortBy::Name,
            ProjectSortDirection::Ascending,
            WeakEntity::new_invalid(),
        );
        assert_eq!(items.len(), 6);

        fn entry(item: &MenuItem) -> (&str, bool) {
            match item {
                MenuItem::Entry {
                    label, selected, ..
                } => (label.as_str(), *selected),
                _ => panic!("expected menu entry"),
            }
        }

        assert_eq!(
            entry(&items[0]),
            (tr!("sidebar.sort_last_updated").as_str(), false)
        );
        assert_eq!(
            entry(&items[1]),
            (tr!("sidebar.sort_date_created").as_str(), false)
        );
        assert_eq!(entry(&items[2]), (tr!("sidebar.sort_name").as_str(), true));
        assert!(matches!(items[3], MenuItem::Separator));
        assert_eq!(
            entry(&items[4]),
            (tr!("sidebar.sort_descending").as_str(), false)
        );
        assert_eq!(
            entry(&items[5]),
            (tr!("sidebar.sort_ascending").as_str(), true)
        );
    }

    #[test]
    fn pinned_projects_lead_in_both_sort_directions() {
        let projects =
            ["a", "b", "c", "d"].map(|name| Project::from_path(Path::new("/work").join(name)));
        let [a, b, c, d] = projects.each_ref().map(|project| project.id);
        let pinned = HashSet::from([b, d]);
        for (direction, expected) in [
            (ProjectSortDirection::Ascending, [b, d, a, c]),
            (ProjectSortDirection::Descending, [d, b, c, a]),
        ] {
            let (rows, _) = project_snapshot(
                &[],
                &projects,
                &HashSet::new(),
                &pinned,
                None,
                Filter::All,
                &HashSet::new(),
                &TaskSignals::default(),
                ProjectSortBy::Name,
                direction,
            );
            assert!(rows[..4].iter().all(|row| !row.pinned));
            assert_eq!(
                rows[4..].iter().map(|row| row.filter).collect::<Vec<_>>(),
                expected.map(Filter::Project)
            );
            assert_eq!(
                rows[4..].iter().map(|row| row.pinned).collect::<Vec<_>>(),
                [true, true, false, false]
            );
        }
    }

    #[test]
    fn project_context_menu_offers_pin_path_actions_and_destructive_remove() {
        for (pinned, pin_label) in [(false, tr!("session.pin")), (true, tr!("session.unpin"))] {
            let items =
                project_context_menu_items(Uuid::new_v4(), pinned, WeakEntity::new_invalid());
            let entries: Vec<_> = items
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Entry {
                        label, destructive, ..
                    } => Some((label.to_string(), *destructive)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                entries,
                [
                    (pin_label, false),
                    (crate::platform::reveal_label(), false),
                    (tr!("skills.copy_path"), false),
                    (tr!("common.remove"), true),
                ]
            );
        }
    }

    #[test]
    fn task_signals_roll_up_children_detached_work_compaction_and_failed_processes() {
        use crate::model::SideChatOrigin;

        let project_a = Project::from_path(PathBuf::from("/work/alpha"));
        let project_b = Project::from_path(PathBuf::from("/work/beta"));
        let project_c = Project::from_path(PathBuf::from("/work/gamma"));
        let project_d = Project::from_path(PathBuf::from("/work/delta"));
        let project_e = Project::from_path(PathBuf::from("/work/epsilon"));
        let projects = [
            project_a.clone(),
            project_b.clone(),
            project_c.clone(),
            project_d.clone(),
            project_e.clone(),
        ];

        let started = |project_id, status| {
            let mut session = AgentSession::new(project_id, ProviderKind::Codex);
            session.push_message(MessageRole::User, "hi");
            session.status = status;
            session
        };

        let parent_side_working = started(project_a.id, SessionStatus::Idle);
        let mut side_working = AgentSession::new(project_a.id, ProviderKind::Codex);
        side_working.side_chat = Some(SideChatOrigin {
            parent_session_id: parent_side_working.id,
            anchor: None,
        });
        side_working.status = SessionStatus::Working;

        let parent_side_waiting = started(project_b.id, SessionStatus::Idle);
        let mut side_waiting = AgentSession::new(project_b.id, ProviderKind::Codex);
        side_waiting.side_chat = Some(SideChatOrigin {
            parent_session_id: parent_side_waiting.id,
            anchor: None,
        });
        side_waiting.status = SessionStatus::Waiting;

        let parent_detached_subagent_idle = started(project_c.id, SessionStatus::Idle);
        let parent_detached_subagent_failed = started(project_c.id, SessionStatus::Failed);
        let mut child_with_detached_subagent = AgentSession::new(project_c.id, ProviderKind::Codex);
        child_with_detached_subagent.side_chat = Some(SideChatOrigin {
            parent_session_id: parent_detached_subagent_failed.id,
            anchor: None,
        });
        child_with_detached_subagent.status = SessionStatus::Idle;

        let mut compacting_idle = started(project_d.id, SessionStatus::Idle);
        compacting_idle.active_compaction = Some("compact-1".into());

        let failed_with_proc = started(project_e.id, SessionStatus::Failed);
        let mut child_with_proc = AgentSession::new(project_e.id, ProviderKind::Codex);
        child_with_proc.side_chat = Some(SideChatOrigin {
            parent_session_id: failed_with_proc.id,
            anchor: None,
        });
        child_with_proc.status = SessionStatus::Idle;

        let sessions = [
            parent_side_working.clone(),
            side_working,
            parent_side_waiting.clone(),
            side_waiting,
            parent_detached_subagent_idle.clone(),
            parent_detached_subagent_failed.clone(),
            child_with_detached_subagent.clone(),
            compacting_idle.clone(),
            failed_with_proc.clone(),
            child_with_proc.clone(),
        ];

        let parking_ids = HashSet::from([
            parent_detached_subagent_idle.id,
            child_with_detached_subagent.id,
        ]);
        let proc_counts =
            HashMap::from([(failed_with_proc.id, 1usize), (child_with_proc.id, 2usize)]);

        let signals = collect_task_signals(
            &sessions,
            Vec::new(),
            Vec::new(),
            |_| false,
            |_| false,
            |id| parking_ids.contains(&id),
            |id| proc_counts.get(&id).copied().unwrap_or(0),
            HashSet::new(),
        );

        assert_eq!(
            resolve_session_indicator_status(&parent_side_working, &signals),
            SessionStatus::Working
        );
        assert_eq!(
            resolve_session_indicator_status(&parent_side_waiting, &signals),
            SessionStatus::Waiting
        );
        assert_eq!(
            resolve_session_indicator_status(&parent_detached_subagent_idle, &signals),
            SessionStatus::Background
        );
        assert_eq!(
            resolve_session_indicator_status(&parent_detached_subagent_failed, &signals),
            SessionStatus::Background
        );
        assert_eq!(
            resolve_session_indicator_status(&compacting_idle, &signals),
            SessionStatus::Working
        );
        assert_eq!(
            resolve_session_indicator_status(&failed_with_proc, &signals),
            SessionStatus::Failed
        );
        assert_eq!(
            signals.detached_processes.get(&failed_with_proc.id),
            Some(&3)
        );

        let (rows, _) = project_snapshot(
            &sessions,
            &projects,
            &HashSet::new(),
            &HashSet::new(),
            None,
            Filter::All,
            &HashSet::new(),
            &signals,
            ProjectSortBy::default(),
            ProjectSortDirection::default(),
        );
        let activity_by_filter: HashMap<_, _> = rows
            .into_iter()
            .map(|row| (row.filter, row.activity))
            .collect();

        assert_eq!(
            activity_by_filter[&Filter::Project(project_a.id)].running,
            1
        );
        assert_eq!(
            activity_by_filter[&Filter::Project(project_b.id)].waiting,
            1
        );
        assert_eq!(
            activity_by_filter[&Filter::Project(project_c.id)].background,
            2
        );
        assert_eq!(
            activity_by_filter[&Filter::Project(project_d.id)].running,
            1
        );
        assert_eq!(
            activity_by_filter[&Filter::Project(project_e.id)].processes,
            3
        );
    }
}
