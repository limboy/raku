//! Session search opened with the platform's primary shortcut + K.
//!
//! The search field keeps real focus while the list cursor is drawn, matching
//! native pickers. Session title results rebuild when the query changes;
//! persisted transcript matches join from a debounced background
//! SQLite scan. Caret blinks therefore repaint one in-memory snapshot instead
//! of re-fuzzy-matching history or touching storage every frame.

mod preview;

use gpui::{KeyBinding, StyledText, TextRun, actions};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};

use super::command_palette_filters::HistoryQuery;
use super::*;

actions!(
    raku_command_palette,
    [
        SelectNext,
        SelectPrevious,
        NextControl,
        PreviousControl,
        SelectFirst,
        SelectLast,
        SelectPageDown,
        SelectPageUp,
        Confirm,
        Dismiss
    ]
);

const SEARCH_CONTEXT: &str = "CommandPalette > TextInput";
const MAX_TASK_RESULTS: usize = 12;
const MAX_RESUME_RESULTS: usize = 30;
const PROVIDER_SESSION_CATALOG_LIMIT: usize = 250;
const MESSAGE_SEARCH_LIMIT: usize = 50;
const MESSAGE_SEARCH_CACHE_CAPACITY: usize = 24;
const PAGE_STEP: isize = 7;
const MESSAGE_SEARCH_DEBOUNCE: Duration = Duration::from_millis(90);
const SEARCH_ROW_HEIGHT: f32 = 60.0;
const SESSION_ROW_HEIGHT: f32 = 54.0;
const SECTION_HEADER_HEIGHT: f32 = 30.0;
const SECTION_TOP_MARGIN: f32 = 8.0;
const RESULT_ROW_HEIGHT: f32 = 44.0;
/// Space between search-view rows, where hover and selection are independent
/// and their backgrounds would otherwise touch.
const SEARCH_ROW_GAP: f32 = 3.0;
const EMPTY_RESULTS_HEIGHT: f32 = 180.0;
const RESULTS_BOTTOM_PADDING: f32 = 8.0;
const MAX_CARD_HEIGHT: f32 = 480.0;

/// Bind list navigation beneath the focused one-line input. This is registered
/// after the input's bindings, although the more-specific key context would
/// win either way.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some(SEARCH_CONTEXT)),
        KeyBinding::new("up", SelectPrevious, Some(SEARCH_CONTEXT)),
        KeyBinding::new("ctrl-n", SelectNext, Some(SEARCH_CONTEXT)),
        KeyBinding::new("ctrl-p", SelectPrevious, Some(SEARCH_CONTEXT)),
        KeyBinding::new("tab", NextControl, Some("CommandPalette")),
        KeyBinding::new("shift-tab", PreviousControl, Some("CommandPalette")),
        KeyBinding::new("home", SelectFirst, Some(SEARCH_CONTEXT)),
        KeyBinding::new("end", SelectLast, Some(SEARCH_CONTEXT)),
        KeyBinding::new("pagedown", SelectPageDown, Some(SEARCH_CONTEXT)),
        KeyBinding::new("pageup", SelectPageUp, Some(SEARCH_CONTEXT)),
        KeyBinding::new("enter", Confirm, Some(SEARCH_CONTEXT)),
        // Bound at the palette, not the field: the query field's own
        // clear-on-escape outranks this (deeper context) while it has text,
        // and an empty field propagates the keystroke down to it.
        KeyBinding::new("escape", Dismiss, Some("CommandPalette")),
    ]);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PaletteSection {
    Tasks,
    Sessions,
    Providers,
    Commands,
}

impl PaletteSection {
    fn label(self) -> String {
        tr!(match self {
            Self::Tasks => "command_palette.tasks",
            Self::Sessions => "command_palette.sessions",
            Self::Providers => "command_palette.providers",
            Self::Commands => "command_palette.commands",
        })
    }

    fn shows_header(self) -> bool {
        matches!(self, Self::Sessions | Self::Commands)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PaletteAction {
    CompactContext(Uuid),
    ChooseResumeProvider,
    SelectResumeProvider(ProviderKind),
    ResumeProviderSession(ProviderSessionSummary),
    SelectTask(Uuid),
    ShowBookmarks,
    BookmarkPage(usize),
    OpenSettings,
    ToggleQuickEntry,
    NewGroupChat,
    OpenAutomations,
    NewAutomation,
    EditAutomation(Uuid),
    RunAutomationNow(Uuid),
    ChooseModel,
    OpenResume,
    NewBrowser,
    NewTerminal,
    NewSimulator,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum CommandPaletteView {
    #[default]
    Search,
    Resume,
    ResumeProviders,
}

#[derive(Clone, Debug)]
pub(super) struct CommandPaletteItem {
    section: PaletteSection,
    label: String,
    detail: Option<String>,
    provider: Option<ProviderKind>,
    action: PaletteAction,
    content_match: Option<crate::persistence::SessionMessageMatch>,
    search_text: String,
    search_aliases: &'static [&'static str],
    order: usize,
    recency: u64,
}

/// Build only session results. Project/provider metadata is presentation, not
/// searchable text; conversation matches arrive from the background scan.
fn session_search_candidates(
    sessions: &[AgentSession],
    projects: &[Project],
    scope: &HistoryQuery,
    message_matches: &HashMap<Uuid, crate::persistence::SessionMessageMatch>,
) -> Vec<CommandPaletteItem> {
    let projects = projects
        .iter()
        .map(|project| (project.id, project.display_name()))
        .filter(|(_, name)| scope.matches_project(name))
        .collect::<HashMap<_, _>>();
    sessions
        .iter()
        .filter(|session| session.is_listed_task())
        .filter(|session| {
            (scope.project.is_none() || projects.contains_key(&session.project_id))
                && ((scope
                    .since
                    .is_none_or(|start| session.created_at as i64 >= start)
                    && scope
                        .before
                        .is_none_or(|end| (session.created_at as i64) < end))
                    || message_matches.contains_key(&session.id))
        })
        .enumerate()
        .map(|(order, session)| {
            let label = session.display_title().to_owned();
            CommandPaletteItem {
                section: PaletteSection::Tasks,
                search_text: label.clone(),
                search_aliases: &[],
                label,
                detail: Some(if session.is_automation() {
                    tr!("automation.title")
                } else {
                    projects
                        .get(&session.project_id)
                        .cloned()
                        .unwrap_or_else(|| tr!("project.no_project_name"))
                }),
                provider: None,
                action: PaletteAction::SelectTask(session.id),
                content_match: message_matches.get(&session.id).cloned(),
                order,
                recency: session.last_reply_at.unwrap_or(session.created_at),
            }
        })
        .collect()
}

/// The palette renders a bounded page. Keep multiple bookmarks in one task
/// separate and preserve the daemon's newest-message-first order.
fn bookmark_page(
    sessions: &[AgentSession],
    projects: &[Project],
    matches: &[crate::persistence::SessionMessageMatch],
    page: usize,
) -> Vec<CommandPaletteItem> {
    let messages = &matches[..matches.len().min(MAX_TASK_RESULTS)];
    let ids = messages
        .iter()
        .map(|m| m.session_id)
        .collect::<HashSet<_>>();
    let by_id = sessions
        .iter()
        .filter(|s| ids.contains(&s.id))
        .map(|s| (s.id, s))
        .collect::<HashMap<_, _>>();
    let mut items = Vec::new();
    for hit in messages {
        let Some(session) = by_id.get(&hit.session_id) else {
            continue;
        };
        items.push(CommandPaletteItem {
            section: PaletteSection::Tasks,
            label: session.display_title().to_owned(),
            detail: projects
                .iter()
                .find(|p| p.id == session.project_id)
                .map(Project::display_name),
            provider: None,
            action: PaletteAction::SelectTask(session.id),
            content_match: Some(hit.clone()),
            order: items.len(),
            recency: 0,
            search_text: String::new(),
            search_aliases: &[],
        });
    }
    for (label, target) in [
        (
            tr!("session_search.next"),
            (MAX_TASK_RESULTS < matches.len()).then_some(page + 1),
        ),
        (tr!("session_search.previous"), page.checked_sub(1)),
    ] {
        if let Some(page) = target {
            items.push(CommandPaletteItem {
                section: PaletteSection::Tasks,
                label,
                detail: None,
                provider: None,
                action: PaletteAction::BookmarkPage(page),
                content_match: None,
                order: items.len(),
                recency: 0,
                search_text: String::new(),
                search_aliases: &[],
            });
        }
    }
    items
}

fn palette_matcher() -> Matcher {
    Matcher::new(nucleo_matcher::Config::DEFAULT)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SearchMatchTier {
    FuzzyTitle,
    AssistantContent,
    UserContent,
    TitleSubstring,
}

fn contains_all_terms_case_insensitive(haystack: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return false;
    }
    let lowered = haystack.to_lowercase();
    terms.iter().all(|term| lowered.contains(term))
}

fn contains_phrase_case_insensitive(haystack: &str, normalized_phrase: &str) -> bool {
    !normalized_phrase.is_empty() && haystack.to_lowercase().contains(normalized_phrase)
}

fn match_item_title(
    item: &CommandPaletteItem,
    pattern: &Pattern,
    terms: &[String],
    matcher: &mut Matcher,
    utf32: &mut Vec<char>,
) -> (bool, Option<u32>) {
    let mut best_substring = None;
    let mut best_fuzzy = None;
    for candidate in
        std::iter::once(item.search_text.as_str()).chain(item.search_aliases.iter().copied())
    {
        let score = pattern.score(Utf32Str::new(candidate, utf32), matcher);
        if contains_all_terms_case_insensitive(candidate, terms) {
            let score = score.unwrap_or(0);
            best_substring = Some(best_substring.map_or(score, |best: u32| best.max(score)));
        } else if let Some(score) = score {
            best_fuzzy = Some(best_fuzzy.map_or(score, |best: u32| best.max(score)));
        }
    }
    if let Some(score) = best_substring {
        (true, Some(score))
    } else {
        (false, best_fuzzy)
    }
}

fn session_search_results(
    candidates: Vec<CommandPaletteItem>,
    query: &str,
    message_matches_are_current: bool,
    matcher: &mut Matcher,
) -> Vec<CommandPaletteItem> {
    let query = query.trim();
    if query.is_empty() {
        let mut recent = candidates;
        recent.sort_by(|left, right| {
            right
                .recency
                .cmp(&left.recency)
                .then(left.order.cmp(&right.order))
        });
        recent.truncate(MAX_TASK_RESULTS);
        for item in &mut recent {
            item.content_match = None;
        }
        return recent;
    }

    let terms = query
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    let normalized_phrase = terms.join(" ");
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut utf32 = Vec::new();
    let mut scored = candidates
        .into_iter()
        .filter_map(|mut item| {
            let (title_substring, title_score) =
                match_item_title(&item, &pattern, &terms, matcher, &mut utf32);
            let snippet_matches = item.content_match.as_ref().is_some_and(|matched| {
                contains_all_terms_case_insensitive(&matched.snippet, &terms)
            });
            let current_content_match = message_matches_are_current && item.content_match.is_some();
            if !snippet_matches && !current_content_match {
                item.content_match = None;
            }

            let (tier, score) = if title_substring {
                (SearchMatchTier::TitleSubstring, title_score.unwrap_or(0))
            } else if let Some(matched) = item.content_match.as_ref() {
                let tier = match matched.source {
                    MessageRole::User => SearchMatchTier::UserContent,
                    MessageRole::Assistant | MessageRole::System => {
                        SearchMatchTier::AssistantContent
                    }
                };
                let score = u32::from(contains_phrase_case_insensitive(
                    &matched.snippet,
                    &normalized_phrase,
                ));
                (tier, score)
            } else if let Some(score) = title_score {
                (SearchMatchTier::FuzzyTitle, score)
            } else {
                return None;
            };

            Some(ScoredPaletteItem { tier, score, item })
        })
        .collect::<Vec<_>>();
    scored.sort_by(|left, right| {
        right
            .tier
            .cmp(&left.tier)
            .then(right.score.cmp(&left.score))
            .then(right.item.recency.cmp(&left.item.recency))
            .then(left.item.order.cmp(&right.item.order))
    });
    scored.truncate(MAX_TASK_RESULTS);
    scored.into_iter().map(|scored| scored.item).collect()
}

struct ScoredPaletteItem {
    tier: SearchMatchTier,
    score: u32,
    item: CommandPaletteItem,
}

fn next_selection_index(selected: usize, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let selected = selected.min(len - 1);
    Some(if delta == isize::MIN {
        0
    } else if delta == isize::MAX {
        len - 1
    } else if delta.unsigned_abs() > 1 {
        (selected as isize + delta).clamp(0, len.saturating_sub(1) as isize) as usize
    } else {
        (selected as isize + delta).rem_euclid(len as isize) as usize
    })
}

fn find_highlight_ranges(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let query = query.trim();
    if query.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let lowered = text.to_ascii_lowercase();
    let mut terms = query.split_whitespace().collect::<Vec<_>>();
    terms.sort_by_key(|term| std::cmp::Reverse(term.len()));
    let mut ranges = Vec::new();
    for term in terms {
        let needle = term.to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        let mut offset = 0;
        while let Some(found) = lowered[offset..].find(&needle) {
            let start = offset + found;
            let end = start + needle.len();
            if text.is_char_boundary(start) && text.is_char_boundary(end) {
                ranges.push(start..end);
            }
            offset = end;
        }
    }
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<std::ops::Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

fn push_highlighted_runs(
    runs: &mut Vec<TextRun>,
    text: &str,
    query: &str,
    normal: (gpui::Font, Hsla),
    emphasized: (gpui::Font, Hsla),
    wash: Hsla,
) {
    let mut push = |len: usize, matched: bool| {
        if len > 0 {
            let (font, color) = if matched { &emphasized } else { &normal };
            runs.push(TextRun {
                len,
                background_color: matched.then_some(wash),
                font: font.clone(),
                color: *color,
                underline: None,
                strikethrough: None,
            });
        }
    };
    let mut cursor = 0;
    for range in find_highlight_ranges(text, query) {
        push(range.start - cursor, false);
        push(range.len(), true);
        cursor = range.end;
    }
    push(text.len() - cursor, false);
}

fn palette_title_text(
    title: &str,
    query: &str,
    highlighted: bool,
    window: &Window,
    theme: Theme,
) -> StyledText {
    let mut normal_font = window.text_style().font();
    normal_font.weight = if highlighted {
        FontWeight::MEDIUM
    } else {
        DEFAULT_FONT_WEIGHT
    };
    let mut emphasized_font = normal_font.clone();
    emphasized_font.weight = FontWeight::SEMIBOLD;
    let mut runs = Vec::new();
    push_highlighted_runs(
        &mut runs,
        title,
        query,
        (normal_font, theme.text),
        (emphasized_font, theme.text),
        MarkdownPalette::from_theme(&theme).search_match,
    );
    StyledText::new(title.to_owned()).with_runs(runs)
}

fn session_metadata(item: &CommandPaletteItem, now: u64, theme: Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(5.))
        .text_size(sp(12.))
        .line_height(sp(16.))
        .text_color(theme.text_secondary)
        .when_some(item.detail.as_ref(), |row, project| {
            row.child(icon("icons/ant/folder.svg", 12., theme.text_secondary))
                .child(div().min_w_0().truncate().child(project.clone()))
        })
        .when(item.recency > 0, |row| {
            row.child(
                div()
                    .ml_auto()
                    .flex_none()
                    .child(sidebar::format_time_ago(now.saturating_sub(item.recency))),
            )
        })
}

fn command_palette_row_height(item: &CommandPaletteItem) -> f32 {
    if matches!(item.action, PaletteAction::SelectTask(_)) {
        SESSION_ROW_HEIGHT
    } else {
        RESULT_ROW_HEIGHT
    }
}

fn should_show_command_palette_empty_state(result_count: usize, search_pending: bool) -> bool {
    result_count == 0 && !search_pending
}

fn should_keep_previous_command_palette_results(
    next_result_count: usize,
    search_pending: bool,
    previous_result_count: usize,
) -> bool {
    next_result_count == 0 && search_pending && previous_result_count > 0
}

fn same_provider_session(left: &ProviderResumeCursor, right: &ProviderResumeCursor) -> bool {
    left.provider() == right.provider() && left.native_id() == right.native_id()
}

fn palette_scroll_index(results: &[CommandPaletteItem], selected: usize) -> usize {
    let mut headers = 0;
    let mut previous = None;
    for item in results.iter().take(selected + 1) {
        if previous != Some(item.section) {
            headers += usize::from(item.section.shows_header());
            previous = Some(item.section);
        }
    }
    selected + headers
}

fn command_palette_results_height(results: &[CommandPaletteItem], show_empty_state: bool) -> f32 {
    if show_empty_state {
        EMPTY_RESULTS_HEIGHT
    } else {
        let mut previous_section = None;
        results
            .iter()
            .map(|item| {
                let section_leading_height = if previous_section != Some(item.section) {
                    if item.section.shows_header() {
                        SECTION_HEADER_HEIGHT
                    } else {
                        SECTION_TOP_MARGIN
                    }
                } else {
                    0.0
                };
                if previous_section != Some(item.section) {
                    previous_section = Some(item.section);
                }
                section_leading_height + command_palette_row_height(item)
            })
            .sum()
    }
}

// A relative date token can resolve to a different interval after midnight.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct HistorySearchKey {
    query: String,
    page: usize,
    since: Option<i64>,
    before: Option<i64>,
}

pub(super) struct CommandPaletteUi {
    panel: preview::SearchPanel,
    search: Entity<TextInput>,
    open: bool,
    focus_generation: u64,
    previous_focus: Option<FocusHandle>,
    view: CommandPaletteView,
    results: Vec<CommandPaletteItem>,
    message_searches: QueryCache<HistorySearchKey, Vec<crate::persistence::SessionMessageMatch>>,
    active_message_query: Option<HistorySearchKey>,
    message_matches: Arc<Vec<crate::persistence::SessionMessageMatch>>,
    history_query: HistoryQuery,
    selection_moved: bool,
    retained_results: bool,
    message_search_pending: bool,
    provider_sessions: Vec<ProviderSessionSummary>,
    resume_provider: ProviderKind,
    provider_sessions_pending: bool,
    provider_session_import: Option<ProviderResumeCursor>,
    provider_session_error: Option<String>,
    provider_session_generation: u64,
    selected: usize,
    scroll: ScrollHandle,
    results_scrollbar: Rc<ScrollbarState>,
    matcher: Matcher,
}

impl CommandPaletteUi {
    pub(super) fn new(search: Entity<TextInput>, cx: &mut App) -> Self {
        Self {
            panel: preview::SearchPanel::new(cx),
            search,
            open: false,
            focus_generation: 0,
            previous_focus: None,
            view: CommandPaletteView::Search,
            results: Vec::new(),
            message_searches: QueryCache::new(MESSAGE_SEARCH_CACHE_CAPACITY),
            active_message_query: None,
            message_matches: Arc::default(),
            history_query: HistoryQuery::default(),
            selection_moved: false,
            retained_results: false,
            message_search_pending: false,
            provider_sessions: Vec::new(),
            resume_provider: ProviderKind::default(),
            provider_sessions_pending: false,
            provider_session_import: None,
            provider_session_error: None,
            provider_session_generation: 0,
            selected: 0,
            scroll: ScrollHandle::new(),
            results_scrollbar: ScrollbarState::new(),
            matcher: palette_matcher(),
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn look_up_at(
        &self,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        if !self.open {
            return None;
        }
        if let Some((request, _)) = self.search.read(cx).look_up_request_at(position) {
            return Some(request);
        }
        if self.view == CommandPaletteView::Search {
            return md::render::look_up_at(self.panel.selection(), position).map(|(req, _)| req);
        }
        None
    }

    pub(super) fn look_up_selection(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        if !self.open {
            return None;
        }
        let search = self.search.read(cx);
        if search.focus().is_focused(window)
            && let Some((request, _)) = search.look_up_request_at_selection()
        {
            return Some(request);
        }
        if self.view == CommandPaletteView::Search {
            return md::render::look_up_selection(self.panel.selection()).map(|(req, _)| req);
        }
        None
    }
}

impl Raku {
    pub(super) fn open_resume_picker_action(
        &mut self,
        _: &OpenResumePicker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.command_palette.open {
            self.open_command_palette(window, cx);
        }
        self.open_command_palette_resume_view(None, cx);
    }

    pub(super) fn toggle_command_palette_action(
        &mut self,
        _: &ToggleCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.command_palette.open {
            self.close_command_palette(window, cx);
        } else {
            self.open_command_palette(window, cx);
        }
    }

    fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open_menus = self
            .menus
            .borrow()
            .values()
            .filter(|menu| menu.is_open())
            .cloned()
            .collect::<Vec<_>>();
        // A focused picker input disappears when its menu closes. Restore to a
        // durable surface instead of remembering that soon-detached handle.
        self.command_palette.previous_focus = if open_menus.is_empty() {
            window.focused(cx)
        } else {
            Some(self.composer_focus(cx))
        };

        self.command_palette.panel.prepare(
            &self.state.projects,
            self.navigation.projectless_root.as_deref(),
        );
        self.command_palette.results_scrollbar.reset();
        self.command_palette.open = true;
        self.command_palette.view = CommandPaletteView::Search;
        self.command_palette.focus_generation =
            self.command_palette.focus_generation.wrapping_add(1);
        self.command_palette.history_query = HistoryQuery::default();
        self.command_palette.message_searches.clear();
        self.command_palette.active_message_query = None;
        self.command_palette.message_matches = Arc::default();
        self.command_palette.message_search_pending = false;
        self.command_palette.provider_sessions.clear();
        self.command_palette.provider_sessions_pending = false;
        self.command_palette.provider_session_import = None;
        self.command_palette.provider_session_error = None;
        self.command_palette.provider_session_generation = self
            .command_palette
            .provider_session_generation
            .wrapping_add(1);
        let focus_generation = self.command_palette.focus_generation;
        self.command_palette.search.update(cx, |input, cx| {
            input.set_placeholder(tr!("session_search.placeholder"), cx);
            input.clear(cx);
        });
        self.refresh_command_palette_results("", false, cx);

        // Closing an open GPUI menu can call its toggle observers back into
        // this entity, so release this action listener's mutable borrow first.
        if !open_menus.is_empty() {
            window.defer(cx, move |window, cx| {
                for menu in open_menus {
                    menu.close(window, cx);
                }
            });
        }

        // Hand focus over in this effect cycle, before the first draw. Waiting
        // for frame callbacks first paints an unfocused popup, then refreshes
        // the entire workspace when focus eventually arrives.
        let focus = self.command_palette.search.read(cx).focus();
        let weak = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let should_focus = weak
                .update(cx, |this, _| {
                    this.command_palette.open
                        && this.command_palette.focus_generation == focus_generation
                })
                .unwrap_or(false);
            if should_focus {
                window.focus(&focus, cx);
            }
        });
        cx.notify();
    }

    pub(super) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.command_palette.open {
            return;
        }
        self.command_palette.open = false;
        self.command_palette.panel.close(window, cx);
        self.command_palette.focus_generation =
            self.command_palette.focus_generation.wrapping_add(1);
        self.command_palette.active_message_query = None;
        self.command_palette.message_search_pending = false;
        self.command_palette.provider_sessions_pending = false;
        self.command_palette.provider_session_import = None;
        self.command_palette.provider_session_generation = self
            .command_palette
            .provider_session_generation
            .wrapping_add(1);
        if let Some(previous_focus) = self.command_palette.previous_focus.take() {
            window.focus(&previous_focus, cx);
        }
        cx.notify();
    }

    fn leave_command_palette_resume_provider_view(&mut self, cx: &mut Context<Self>) {
        self.command_palette.view = CommandPaletteView::Resume;
        self.command_palette.search.update(cx, |input, cx| {
            input.set_placeholder(tr!("command_palette.resume_placeholder"), cx);
            input.clear(cx);
        });
        self.refresh_command_palette_results("", false, cx);
        cx.notify();
    }

    fn dismiss_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.command_palette.view {
            CommandPaletteView::Search | CommandPaletteView::Resume => {
                self.close_command_palette(window, cx)
            }
            CommandPaletteView::ResumeProviders => {
                self.leave_command_palette_resume_provider_view(cx)
            }
        }
    }

    pub(super) fn refresh_command_palette_localized_text(&mut self, cx: &mut Context<Self>) {
        let placeholder = match self.command_palette.view {
            CommandPaletteView::Search => tr!("session_search.placeholder"),
            CommandPaletteView::Resume => tr!("command_palette.resume_placeholder"),
            CommandPaletteView::ResumeProviders => {
                tr!("command_palette.resume_provider_placeholder")
            }
        };
        self.command_palette
            .search
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
        if self.command_palette.open {
            let query = self.command_palette.search.read(cx).content().to_owned();
            self.refresh_command_palette_results(&query, true, cx);
        }
    }

    pub(super) fn command_palette_query_edited(&mut self, query: &str, cx: &mut Context<Self>) {
        if !self.command_palette.open {
            return;
        }
        if matches!(
            self.command_palette.view,
            CommandPaletteView::Resume | CommandPaletteView::ResumeProviders
        ) {
            self.refresh_command_palette_results(query, false, cx);
            cx.notify();
            return;
        }
        self.search_history_page(query, 0, cx);
    }

    fn search_history_page(&mut self, input: &str, page: usize, cx: &mut Context<Self>) {
        let query = input.trim().to_owned();
        self.command_palette.selection_moved = false;
        self.command_palette.history_query = HistoryQuery::parse(&query);
        let scope = &self.command_palette.history_query;
        let key = HistorySearchKey {
            query: query.clone(),
            page,
            since: scope.since,
            before: scope.before,
        };
        let needs_search = scope.saved || !scope.text.is_empty();
        self.command_palette.active_message_query = needs_search.then(|| key.clone());
        let fetch = if !needs_search {
            self.command_palette.message_matches = Arc::default();
            self.command_palette.message_search_pending = false;
            None
        } else {
            match self.command_palette.message_searches.read(&key) {
                Query::Ready(matches) => {
                    self.command_palette.message_matches = matches;
                    self.command_palette.message_search_pending = false;
                    None
                }
                Query::Pending => {
                    self.command_palette.message_search_pending = true;
                    None
                }
                Query::Missing(token) => {
                    self.command_palette.message_search_pending = true;
                    Some(token)
                }
            }
        };
        self.refresh_command_palette_results(&query, false, cx);
        cx.notify();

        let Some(token) = fetch else {
            return;
        };
        let scope = &self.command_palette.history_query;
        let mut filters = scope.filters(&self.state.projects, &self.state.message_bookmarks);
        let limit = if scope.saved {
            filters.offset = page * MAX_TASK_RESULTS;
            // Fetch one extra hit for the next-page control.
            MAX_TASK_RESULTS + 1
        } else {
            MESSAGE_SEARCH_LIMIT
        };
        let search = self
            .store
            .session_message_search(filters, scope.text.clone(), limit);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(MESSAGE_SEARCH_DEBOUNCE)
                .await;
            let current = this
                .update(cx, |this, _| {
                    this.command_palette.open
                        && this.command_palette.view == CommandPaletteView::Search
                        && this.command_palette.active_message_query.as_ref() == Some(&key)
                })
                .unwrap_or(false);
            if !current {
                let _ = this.update(cx, |this, _| {
                    this.command_palette.message_searches.abandon(token)
                });
                return;
            }

            let matches = cx
                .background_executor()
                .spawn(async move { search().unwrap_or_default() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this
                    .command_palette
                    .message_searches
                    .fulfill(token, matches)
                {
                    return;
                }
                if !this.command_palette.open
                    || this.command_palette.view != CommandPaletteView::Search
                    || this.command_palette.active_message_query.as_ref() != Some(&key)
                {
                    return;
                }
                let Query::Ready(matches) = this.command_palette.message_searches.read(&key) else {
                    return;
                };
                this.command_palette.message_matches = matches;
                this.command_palette.message_search_pending = false;
                // Keep an explicit title selection when the slower body matches land.
                this.refresh_command_palette_results(
                    &query,
                    this.command_palette.selection_moved,
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn command_palette_resume_candidates(&self) -> Vec<CommandPaletteItem> {
        let now = unix_time();
        self.command_palette
            .provider_sessions
            .iter()
            .filter(|native| {
                !self.state.sessions.iter().any(|session| {
                    session.provider_cursor.as_ref().is_some_and(|cursor| {
                        cursor.provider() == native.provider()
                            && cursor.native_id() == native.cursor.native_id()
                    })
                })
            })
            .enumerate()
            .map(|(order, native)| {
                let provider = native.provider();
                let age = super::sidebar::format_time_ago(now.saturating_sub(native.updated_at));
                let path = native.cwd.to_string_lossy();
                CommandPaletteItem {
                    section: PaletteSection::Sessions,
                    label: native.title.clone(),
                    detail: Some(format!("{} · {} · {age}", provider.short_name(), path)),
                    provider: Some(provider),
                    action: PaletteAction::ResumeProviderSession(native.clone()),
                    content_match: None,
                    search_text: format!(
                        "{} {} {} {} {} resume continue terminal cli session conversation",
                        native.title,
                        path,
                        provider.short_name(),
                        provider.display_name(),
                        native.cursor.native_id(),
                    ),
                    search_aliases: &[],
                    order,
                    recency: native.updated_at,
                }
            })
            .collect()
    }

    fn command_palette_resume_provider_selector(&self) -> CommandPaletteItem {
        let provider = self.command_palette.resume_provider;
        CommandPaletteItem {
            section: PaletteSection::Providers,
            label: provider.display_name().to_owned(),
            detail: Some(tr!("command_palette.change_provider")),
            provider: Some(provider),
            action: PaletteAction::ChooseResumeProvider,
            content_match: None,
            search_text: format!(
                "{} {} change select provider agent cli",
                provider.short_name(),
                provider.display_name()
            ),
            search_aliases: &[],
            order: 0,
            recency: u64::MAX,
        }
    }

    fn command_palette_resume_provider_candidates(&self) -> Vec<CommandPaletteItem> {
        ProviderKind::ALL
            .into_iter()
            .filter(|provider| {
                *provider == self.command_palette.resume_provider
                    || !self.state.disabled_providers.contains(provider)
            })
            .enumerate()
            .map(|(order, provider)| CommandPaletteItem {
                section: PaletteSection::Providers,
                label: provider.display_name().to_owned(),
                detail: (provider == self.command_palette.resume_provider)
                    .then(|| tr!("command_palette.current_provider")),
                provider: Some(provider),
                action: PaletteAction::SelectResumeProvider(provider),
                content_match: None,
                search_text: format!(
                    "{} {} provider agent cli terminal session",
                    provider.short_name(),
                    provider.display_name()
                ),
                search_aliases: &[],
                order,
                recency: 0,
            })
            .collect()
    }

    fn refresh_command_palette_resume_results(&mut self, query: &str, preserve_selection: bool) {
        let query = query.trim();
        let selected_action = preserve_selection.then(|| {
            self.command_palette
                .results
                .get(self.command_palette.selected)
                .map(|item| item.action.clone())
        });
        let mut candidates = self.command_palette_resume_candidates();
        if query.is_empty() {
            candidates.sort_by(|a, b| b.recency.cmp(&a.recency).then(a.order.cmp(&b.order)));
            candidates.truncate(MAX_RESUME_RESULTS);
            self.command_palette.results = candidates;
        } else {
            let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
            let mut utf32 = Vec::new();
            let mut scored = candidates
                .into_iter()
                .filter_map(|item| {
                    pattern
                        .score(
                            Utf32Str::new(&item.search_text, &mut utf32),
                            &mut self.command_palette.matcher,
                        )
                        .map(|score| ScoredPaletteItem {
                            tier: SearchMatchTier::TitleSubstring,
                            score,
                            item,
                        })
                })
                .collect::<Vec<_>>();
            scored.sort_by(|a, b| {
                b.score
                    .cmp(&a.score)
                    .then(b.item.recency.cmp(&a.item.recency))
                    .then(a.item.order.cmp(&b.item.order))
            });
            scored.truncate(MAX_RESUME_RESULTS);
            self.command_palette.results = scored.into_iter().map(|scored| scored.item).collect();
        }
        let provider_selector = self.command_palette_resume_provider_selector();
        self.command_palette.results.insert(0, provider_selector);
        self.command_palette.selected = selected_action
            .flatten()
            .and_then(|action| {
                self.command_palette
                    .results
                    .iter()
                    .position(|item| item.action == action)
            })
            .unwrap_or_else(|| usize::from(self.command_palette.results.len() > 1));
        let scroll_index = self.command_palette_scroll_index(self.command_palette.selected);
        self.command_palette.scroll.scroll_to_item(scroll_index);
    }

    fn refresh_command_palette_resume_provider_results(
        &mut self,
        query: &str,
        preserve_selection: bool,
    ) {
        let selected_action = preserve_selection.then(|| {
            self.command_palette
                .results
                .get(self.command_palette.selected)
                .map(|item| item.action.clone())
        });
        let query = query.trim();
        let mut candidates = self.command_palette_resume_provider_candidates();
        if !query.is_empty() {
            let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
            let mut utf32 = Vec::new();
            let mut scored = candidates
                .into_iter()
                .filter_map(|item| {
                    pattern
                        .score(
                            Utf32Str::new(&item.search_text, &mut utf32),
                            &mut self.command_palette.matcher,
                        )
                        .map(|score| ScoredPaletteItem {
                            tier: SearchMatchTier::TitleSubstring,
                            score,
                            item,
                        })
                })
                .collect::<Vec<_>>();
            scored.sort_by(|left, right| {
                right
                    .score
                    .cmp(&left.score)
                    .then(left.item.order.cmp(&right.item.order))
            });
            candidates = scored.into_iter().map(|scored| scored.item).collect();
        }
        self.command_palette.results = candidates;
        self.command_palette.selected = selected_action
            .flatten()
            .and_then(|action| {
                self.command_palette
                    .results
                    .iter()
                    .position(|item| item.action == action)
            })
            .or_else(|| {
                self.command_palette.results.iter().position(|item| {
                    item.action
                        == PaletteAction::SelectResumeProvider(self.command_palette.resume_provider)
                })
            })
            .unwrap_or(0);
        self.command_palette
            .scroll
            .scroll_to_item(self.command_palette_scroll_index(self.command_palette.selected));
    }

    fn refresh_command_palette_results(
        &mut self,
        query: &str,
        preserve_selection: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_command_palette_results(query, preserve_selection);
        self.refresh_palette_preview(cx);
    }

    fn update_command_palette_results(&mut self, query: &str, preserve_selection: bool) {
        self.command_palette.retained_results = false;
        match self.command_palette.view {
            CommandPaletteView::Resume => {
                self.refresh_command_palette_resume_results(query, preserve_selection);
                return;
            }
            CommandPaletteView::ResumeProviders => {
                self.refresh_command_palette_resume_provider_results(query, preserve_selection);
                return;
            }
            CommandPaletteView::Search => {}
        }
        let query = query.trim();
        let selected_action = preserve_selection.then(|| {
            self.command_palette
                .results
                .get(self.command_palette.selected)
                .map(|item| item.action.clone())
        });
        let current = !self.command_palette.message_search_pending
            && self
                .command_palette
                .active_message_query
                .as_ref()
                .is_some_and(|key| key.query == query);
        let scope = &self.command_palette.history_query;
        if scope.saved {
            self.command_palette.results = if current {
                bookmark_page(
                    &self.state.sessions,
                    &self.state.projects,
                    &self.command_palette.message_matches,
                    self.command_palette
                        .active_message_query
                        .as_ref()
                        .map_or(0, |key| key.page),
                )
            } else {
                Vec::new()
            };
            self.command_palette.selected = 0;
            self.command_palette.scroll.scroll_to_item(0);
            return;
        }
        let query = scope.text.as_str();
        let matches = if current {
            self.command_palette
                .message_matches
                .iter()
                .cloned()
                .map(|m| (m.session_id, m))
                .collect()
        } else {
            HashMap::new()
        };
        let mut candidates =
            session_search_candidates(&self.state.sessions, &self.state.projects, scope, &matches);
        if !scope.filtered() {
            self.add_palette_commands(&mut candidates);
        }
        let next_results = session_search_results(
            candidates,
            query,
            current,
            &mut self.command_palette.matcher,
        );
        // This is the palette equivalent of TanStack Query's
        // `keepPreviousData`: never replace useful rows with a transient blank
        // frame while the transcript query is still in flight.
        if !scope.filtered()
            && should_keep_previous_command_palette_results(
                next_results.len(),
                self.command_palette.message_search_pending,
                self.command_palette.results.len(),
            )
        {
            // Leave the previous snapshot painted, but not actionable under a new query.
            self.command_palette.retained_results = true;
            self.command_palette.selected = 0;
            self.command_palette.scroll.scroll_to_item(0);
            return;
        }
        self.command_palette.results = next_results;
        self.command_palette.selected = selected_action
            .flatten()
            .and_then(|action| {
                self.command_palette
                    .results
                    .iter()
                    .position(|item| item.action == action)
            })
            .unwrap_or(0);
        let scroll_index = self.command_palette_scroll_index(self.command_palette.selected);
        self.command_palette.scroll.scroll_to_item(scroll_index);
    }

    fn add_palette_commands(&self, candidates: &mut Vec<CommandPaletteItem>) {
        for (key, aliases, action) in [
            (
                "session_search.saved",
                &["bookmarks", "saved messages", "favorites", "收藏"][..],
                PaletteAction::ShowBookmarks,
            ),
            (
                "command_palette.settings",
                &["settings", "preferences", "config", "theme"][..],
                PaletteAction::OpenSettings,
            ),
            (
                "quick_entry.title",
                &[
                    "quick entry",
                    "quick",
                    "prompt",
                    "floating",
                    "inbox",
                    "快速输入",
                ][..],
                PaletteAction::ToggleQuickEntry,
            ),
            (
                "menu.new_group_chat",
                &["group chat", "group", "agents", "members", "multi", "team"][..],
                PaletteAction::NewGroupChat,
            ),
            (
                "automation.command_open",
                &["scheduled", "automations", "schedule", "timer", "cron"][..],
                PaletteAction::OpenAutomations,
            ),
            (
                "automation.command_new",
                &[
                    "new scheduled",
                    "scheduled task",
                    "new automation",
                    "automation",
                    "schedule",
                    "timer",
                    "cron",
                ][..],
                PaletteAction::NewAutomation,
            ),
            (
                "command_palette.choose_model",
                &["choose model", "model", "models", "provider"][..],
                PaletteAction::ChooseModel,
            ),
            (
                "command_palette.resume",
                &[
                    "resume",
                    "continue",
                    "terminal session",
                    "terminal",
                    "session",
                ][..],
                PaletteAction::OpenResume,
            ),
            (
                "command_palette.new_browser",
                &["browser", "web", "url", "localhost", "open url"][..],
                PaletteAction::NewBrowser,
            ),
            (
                "command_palette.new_terminal",
                &["terminal", "shell", "console", "pty"][..],
                PaletteAction::NewTerminal,
            ),
            (
                "command_palette.new_simulator",
                &["simulator", "ios", "iphone", "ipad", "xcode"][..],
                PaletteAction::NewSimulator,
            ),
        ] {
            if action == PaletteAction::ChooseModel
                && !self
                    .selected_session()
                    .is_some_and(|session| session.can_choose_model(session.provider))
            {
                continue;
            }
            let label = tr!(key);
            candidates.push(CommandPaletteItem {
                section: PaletteSection::Commands,
                search_text: label.clone(),
                search_aliases: aliases,
                label,
                detail: None,
                provider: None,
                action,
                content_match: None,
                order: candidates.len(),
                recency: 0,
            });
        }
        if let Some(session) = self.selected_session()
            && session.is_automation()
        {
            let label = tr!("automation.command_edit");
            candidates.push(CommandPaletteItem {
                section: PaletteSection::Commands,
                search_text: label.clone(),
                search_aliases: &[
                    "scheduled",
                    "scheduled task",
                    "automation",
                    "edit",
                    "schedule",
                    "timer",
                    "cron",
                ],
                label,
                detail: Some(session.display_title().to_owned()),
                provider: Some(session.provider),
                action: PaletteAction::EditAutomation(session.id),
                content_match: None,
                order: candidates.len(),
                recency: 0,
            });
            if !self.is_automation_running(session.id) {
                let run_label = tr!("automation.command_run_now");
                candidates.push(CommandPaletteItem {
                    section: PaletteSection::Commands,
                    search_text: run_label.clone(),
                    search_aliases: &[
                        "scheduled",
                        "scheduled task",
                        "automation",
                        "run now",
                        "run",
                        "schedule",
                    ],
                    label: run_label,
                    detail: Some(session.display_title().to_owned()),
                    provider: Some(session.provider),
                    action: PaletteAction::RunAutomationNow(session.id),
                    content_match: None,
                    order: candidates.len(),
                    recency: 0,
                });
            }
        }
        if let Some(session) = self.selected_session()
            && session.provider.capabilities().compaction.manual
            && session.provider_cursor.is_some()
            && !session.is_busy()
            && session.active_compaction.is_none()
        {
            let label = tr!("compaction.action");
            candidates.push(CommandPaletteItem {
                section: PaletteSection::Tasks,
                search_text: label.clone(),
                search_aliases: &["compact context", "compact", "context"],
                label,
                detail: Some(session.display_title().to_owned()),
                provider: Some(session.provider),
                action: PaletteAction::CompactContext(session.id),
                content_match: None,
                order: candidates.len(),
                recency: 0,
            });
        }
    }

    fn command_palette_scroll_index(&self, selected: usize) -> usize {
        palette_scroll_index(&self.command_palette.results, selected)
    }

    fn move_command_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.command_palette.results.len();
        let Some(next) = next_selection_index(self.command_palette.selected, len, delta) else {
            return;
        };
        self.command_palette.selection_moved = !self.command_palette.retained_results;
        self.command_palette.selected = next;
        self.command_palette
            .scroll
            .scroll_to_item(self.command_palette_scroll_index(next));
        self.refresh_palette_preview(cx);
        cx.notify();
    }

    fn set_command_palette_selection(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.command_palette.results.len() || self.command_palette.retained_results {
            return;
        }
        self.command_palette.selection_moved = true;
        if self.command_palette.selected != index {
            self.command_palette.selected = index;
            self.refresh_palette_preview(cx);
            cx.notify();
        }
    }

    fn default_resume_provider(&self) -> ProviderKind {
        self.selected_session()
            .map(|session| session.provider)
            .or_else(|| {
                ProviderKind::ALL
                    .into_iter()
                    .find(|provider| !self.state.disabled_providers.contains(provider))
            })
            .unwrap_or_default()
    }

    fn open_command_palette_resume_provider_view(&mut self, cx: &mut Context<Self>) {
        self.command_palette.view = CommandPaletteView::ResumeProviders;
        self.command_palette.search.update(cx, |input, cx| {
            input.set_placeholder(tr!("command_palette.resume_provider_placeholder"), cx);
            input.clear(cx);
        });
        self.refresh_command_palette_results("", false, cx);
        cx.notify();
    }

    fn open_command_palette_resume_view(
        &mut self,
        provider: Option<ProviderKind>,
        cx: &mut Context<Self>,
    ) {
        let provider = provider.unwrap_or_else(|| self.default_resume_provider());
        self.command_palette.view = CommandPaletteView::Resume;
        self.command_palette.active_message_query = None;
        self.command_palette.message_search_pending = false;
        self.command_palette.resume_provider = provider;
        self.command_palette.provider_sessions.clear();
        self.command_palette.provider_sessions_pending = true;
        self.command_palette.provider_session_import = None;
        self.command_palette.provider_session_error = None;
        self.command_palette.provider_session_generation = self
            .command_palette
            .provider_session_generation
            .wrapping_add(1);
        let generation = self.command_palette.provider_session_generation;
        self.command_palette.search.update(cx, |input, cx| {
            input.set_placeholder(tr!("command_palette.resume_placeholder"), cx);
            input.clear(cx);
        });
        self.refresh_command_palette_results("", false, cx);
        cx.notify();

        let fetch = self
            .store
            .provider_sessions(provider, PROVIDER_SESSION_CATALOG_LIMIT);
        cx.spawn(async move |raku, cx| {
            let result = cx.background_executor().spawn(async move { fetch() }).await;
            let _ = raku.update(cx, |raku, cx| {
                if !raku.command_palette.open
                    || raku.command_palette.provider_session_generation != generation
                    || raku.command_palette.resume_provider != provider
                {
                    return;
                }
                raku.command_palette.provider_sessions_pending = false;
                match result {
                    Ok(sessions) => {
                        raku.command_palette.provider_sessions = sessions;
                        raku.command_palette.provider_session_error = None;
                    }
                    Err(error) => {
                        raku.command_palette.provider_sessions.clear();
                        raku.command_palette.provider_session_error = Some(error.to_string());
                    }
                }
                if raku.command_palette.view == CommandPaletteView::Resume {
                    let query = raku.command_palette.search.read(cx).content().to_owned();
                    raku.refresh_command_palette_results(&query, false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn import_provider_session(
        &mut self,
        summary: ProviderSessionSummary,
        history: ProviderSessionHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session_id) = self
            .state
            .sessions
            .iter()
            .find(|session| {
                session
                    .provider_cursor
                    .as_ref()
                    .is_some_and(|cursor| same_provider_session(cursor, &summary.cursor))
            })
            .map(|session| session.id)
        {
            self.close_command_palette(window, cx);
            self.select_session(session_id, cx);
            let focus = self.composer_focus(cx);
            window.focus(&focus, cx);
            return;
        }

        let project_id = if let Some(project) = self
            .state
            .projects
            .iter()
            .find(|project| project.path == summary.cwd)
        {
            project.id
        } else {
            let project = Project::from_path(summary.cwd.clone());
            let project_id = project.id;
            self.state.projects.push(project);
            project_id
        };
        let provider = summary.provider();
        let runtime_mode = self
            .selected_session()
            .map(|session| session.runtime_mode)
            .unwrap_or(self.state.last_runtime_mode);
        let now = unix_time();
        let created_at = if summary.created_at == 0 {
            now
        } else {
            summary.created_at
        };
        let updated_at = summary.updated_at.max(created_at);
        let has_history = !history.messages.is_empty() || !history.turns.is_empty();
        let mut session = AgentSession::new(project_id, provider);
        session.runtime_mode = runtime_mode;
        session.auto_title = Some(summary.title);
        session.provider_cursor = Some(summary.cursor);
        session.created_at = created_at;
        session.updated_at = updated_at;
        session.last_reply_at = has_history.then_some(updated_at);
        session.messages = history.messages;
        session.turns = history.turns;
        session.transcript_blocks = history.transcript_blocks;
        session.drop_plan_activities();
        let session_id = session.id;
        self.state.push_session(session);

        self.close_command_palette(window, cx);
        self.select_session(session_id, cx);
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
    }

    fn load_command_palette_provider_session(
        &mut self,
        summary: ProviderSessionSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.command_palette.provider_session_import.is_some() {
            return;
        }
        if let Some(session_id) = self
            .state
            .sessions
            .iter()
            .find(|session| {
                session
                    .provider_cursor
                    .as_ref()
                    .is_some_and(|cursor| same_provider_session(cursor, &summary.cursor))
            })
            .map(|session| session.id)
        {
            self.close_command_palette(window, cx);
            self.select_session(session_id, cx);
            let focus = self.composer_focus(cx);
            window.focus(&focus, cx);
            return;
        }

        self.command_palette.provider_session_import = Some(summary.cursor.clone());
        self.command_palette.provider_session_error = None;
        self.command_palette.provider_session_generation = self
            .command_palette
            .provider_session_generation
            .wrapping_add(1);
        let generation = self.command_palette.provider_session_generation;
        let cursor = summary.cursor.clone();
        let fetch = self
            .store
            .provider_session_history(cursor.clone(), summary.cwd.clone());
        let window_handle = window.window_handle();
        cx.notify();

        cx.spawn(async move |raku, cx| {
            let result = cx.background_executor().spawn(async move { fetch() }).await;
            let update = raku.update(cx, |raku, cx| {
                if !raku.command_palette.open
                    || raku.command_palette.view != CommandPaletteView::Resume
                    || raku.command_palette.provider_session_generation != generation
                    || raku
                        .command_palette
                        .provider_session_import
                        .as_ref()
                        .is_none_or(|pending| !same_provider_session(pending, &cursor))
                {
                    return None;
                }
                match result {
                    Ok(history) => Some((summary, history)),
                    Err(error) => {
                        let error = error.to_string();
                        raku.command_palette.provider_session_import = None;
                        raku.command_palette.provider_session_error = Some(error.clone());
                        raku.show_toast(tr!("command_palette.resume_failed", error = error));
                        cx.notify();
                        None
                    }
                }
            });
            let Ok(Some((summary, history))) = update else {
                return;
            };
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = raku.update(cx, |raku, cx| {
                    if raku.command_palette.open
                        && raku.command_palette.view == CommandPaletteView::Resume
                        && raku.command_palette.provider_session_generation == generation
                    {
                        raku.import_provider_session(summary, history, window, cx);
                    }
                });
            });
        })
        .detach();
    }

    fn execute_command_palette_selection(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.command_palette.retained_results {
            return;
        }
        let index = index.unwrap_or(self.command_palette.selected);
        let Some(action) = self
            .command_palette
            .results
            .get(index)
            .map(|item| item.action.clone())
        else {
            return;
        };

        // Some actions replace the entire preview, including its focused button.
        if self.command_palette.view == CommandPaletteView::Search
            && matches!(
                action,
                PaletteAction::ShowBookmarks
                    | PaletteAction::BookmarkPage(_)
                    | PaletteAction::OpenResume
            )
        {
            window.focus(&self.command_palette.search.read(cx).focus(), cx);
        }
        match action {
            PaletteAction::OpenSettings => {
                self.close_command_palette(window, cx);
                self.open_settings_action(&OpenSettings, window, cx);
            }
            PaletteAction::ToggleQuickEntry => {
                self.close_command_palette(window, cx);
                self.toggle_quick_entry(cx);
            }
            PaletteAction::NewGroupChat => {
                self.close_command_palette(window, cx);
                self.open_group_dialog(window, cx);
            }
            PaletteAction::OpenAutomations => {
                self.close_command_palette(window, cx);
                self.browse_project(SidebarProjectFilter::Automations, cx);
            }
            PaletteAction::NewAutomation => {
                self.close_command_palette(window, cx);
                self.open_new_automation_dialog(window, cx);
            }
            PaletteAction::EditAutomation(session_id) => {
                self.close_command_palette(window, cx);
                self.open_edit_automation_dialog(session_id, window, cx);
            }
            PaletteAction::RunAutomationNow(session_id) => {
                self.close_command_palette(window, cx);
                self.trigger_automation_now(session_id, cx);
            }
            PaletteAction::ChooseModel => {
                self.close_command_palette(window, cx);
                self.toggle_model_picker_action(&ToggleModelPicker, window, cx);
            }
            PaletteAction::OpenResume => self.open_command_palette_resume_view(None, cx),
            PaletteAction::NewBrowser => {
                self.close_command_palette(window, cx);
                self.open_right_panel_surface(right_panel::RightPanelSurface::new_browser(), cx);
            }
            PaletteAction::NewTerminal => {
                self.close_command_palette(window, cx);
                self.open_right_panel_surface(right_panel::RightPanelSurface::new_terminal(), cx);
            }
            PaletteAction::NewSimulator => {
                self.close_command_palette(window, cx);
                self.open_right_panel_surface(right_panel::RightPanelSurface::new_simulator(), cx);
            }
            PaletteAction::CompactContext(session_id) => {
                self.close_command_palette(window, cx);
                self.request_session_compaction(session_id, None, cx);
            }
            PaletteAction::ChooseResumeProvider => {
                self.open_command_palette_resume_provider_view(cx)
            }
            PaletteAction::SelectResumeProvider(provider) => {
                self.open_command_palette_resume_view(Some(provider), cx);
            }
            PaletteAction::ResumeProviderSession(summary) => {
                self.load_command_palette_provider_session(summary, window, cx);
            }
            PaletteAction::ShowBookmarks => {
                self.command_palette
                    .search
                    .update(cx, |input, cx| input.set_content("is:saved ", cx));
            }
            PaletteAction::BookmarkPage(page) => {
                let query = self.command_palette.search.read(cx).content().to_owned();
                self.search_history_page(&query, page, cx);
            }
            PaletteAction::SelectTask(session_id) => {
                let matched = self.command_palette.results[index]
                    .content_match
                    .as_ref()
                    .map(|m| m.message_id);
                let query = self.command_palette.history_query.text.clone();
                self.close_command_palette(window, cx);
                if let Some(id) = matched {
                    self.select_message(session_id, id, query, cx);
                } else {
                    self.select_session(session_id, cx);
                }
                let focus = self.composer_focus(cx);
                window.focus(&focus, cx);
            }
        }
    }

    pub(super) fn render_command_palette(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.command_palette.open {
            return None;
        }
        let theme = Theme::current(cx);
        let search_view = self.command_palette.view == CommandPaletteView::Search;
        let card_width = (f32::from(window.viewport_size().width) - 48.)
            .clamp(0., if search_view { 880. } else { 680. });
        let sidebar_width = (card_width * 0.36).max(306.).min(card_width * 0.5);
        let viewport_height = f32::from(window.viewport_size().height);
        let top = (viewport_height * 0.09).clamp(48.0, 72.0);
        let card_max_height = (viewport_height - top - 36.0)
            .max(SEARCH_ROW_HEIGHT)
            .min(if search_view { 680. } else { MAX_CARD_HEIGHT });
        let selected = self
            .command_palette
            .selected
            .min(self.command_palette.results.len().saturating_sub(1));
        let search_query = &self.command_palette.history_query.text;
        let resume_view = self.command_palette.view == CommandPaletteView::Resume;
        let resume_session_count = self
            .command_palette
            .results
            .iter()
            .filter(|item| matches!(&item.action, PaletteAction::ResumeProviderSession(_)))
            .count();
        let results_pending = match self.command_palette.view {
            CommandPaletteView::Resume => self.command_palette.provider_sessions_pending,
            CommandPaletteView::Search => self.command_palette.message_search_pending,
            CommandPaletteView::ResumeProviders => false,
        };
        let show_empty_state = should_show_command_palette_empty_state(
            if resume_view {
                resume_session_count
            } else {
                self.command_palette.results.len()
            },
            results_pending,
        );
        let show_loading_state = results_pending
            && if resume_view {
                resume_session_count == 0
            } else {
                self.command_palette.results.is_empty()
            };
        let show_placeholder_state = show_empty_state || show_loading_state;
        let (results_height, card_height) = if search_view {
            (
                (card_max_height - SEARCH_ROW_HEIGHT - preview::FOOTER_HEIGHT).max(0.),
                card_max_height,
            )
        } else {
            let available = (card_max_height - SEARCH_ROW_HEIGHT - RESULTS_BOTTOM_PADDING).max(0.);
            let height = command_palette_results_height(
                &self.command_palette.results,
                show_placeholder_state,
            )
            .min(available);
            (height, SEARCH_ROW_HEIGHT + height + RESULTS_BOTTOM_PADDING)
        };

        let mut results = div()
            .id("command-palette-results")
            .h(px(results_height))
            .flex_none()
            .overflow_y_scroll()
            .track_scroll(&self.command_palette.scroll)
            .px(px(8.0))
            .when(search_view, |list| list.pb(px(RESULTS_BOTTOM_PADDING)))
            .when(
                !show_placeholder_state
                    && self
                        .command_palette
                        .results
                        .first()
                        .is_some_and(|item| !item.section.shows_header()),
                |results| results.pt(px(SECTION_TOP_MARGIN)),
            );

        if show_placeholder_state {
            let error = resume_view
                .then(|| self.command_palette.provider_session_error.clone())
                .flatten();
            let (icon_path, title, hint, spinning) = if show_loading_state {
                (
                    "icons/loader-circle.svg",
                    if resume_view {
                        tr!("command_palette.loading_sessions")
                    } else {
                        tr!("session_search.searching")
                    },
                    None,
                    true,
                )
            } else if let Some(error) = error {
                (
                    "icons/alert.svg",
                    tr!("command_palette.could_not_load_sessions"),
                    Some(error),
                    false,
                )
            } else if resume_view {
                (
                    "icons/search.svg",
                    tr!("command_palette.no_resume_sessions"),
                    Some(tr!("command_palette.no_resume_sessions_hint")),
                    false,
                )
            } else if search_view && self.command_palette.history_query.saved {
                (
                    "icons/ant/bookmark.svg",
                    tr!("session_search.no_saved"),
                    None,
                    false,
                )
            } else if search_view {
                let empty_query =
                    search_query.is_empty() && !self.command_palette.history_query.filtered();
                (
                    "icons/search.svg",
                    tr!(if empty_query {
                        "session_search.no_sessions"
                    } else {
                        "session_search.no_results"
                    }),
                    Some(tr!(if empty_query {
                        "session_search.no_sessions_hint"
                    } else {
                        "session_search.no_results_hint"
                    })),
                    false,
                )
            } else {
                (
                    "icons/search.svg",
                    tr!("command_palette.no_matching_providers"),
                    None,
                    false,
                )
            };
            let empty_icon = icon(icon_path, 18.0, theme.text_ghost);
            results = results.child(
                div()
                    .h(px(if search_view {
                        (results_height - RESULTS_BOTTOM_PADDING).max(0.)
                    } else {
                        EMPTY_RESULTS_HEIGHT
                    }))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(if spinning {
                        motion::spin(empty_icon)
                    } else {
                        empty_icon.into_any_element()
                    })
                    .child(
                        div()
                            .mt(px(12.0))
                            .text_size(sp(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_secondary)
                            .child(title),
                    )
                    .when_some(hint, |empty, hint| {
                        empty.child(
                            div()
                                .max_w(px(540.0))
                                .mt(px(5.0))
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .text_color(theme.text_tertiary)
                                .child(hint),
                        )
                    })
                    .when(resume_view && show_loading_state, |empty| {
                        let provider = self.command_palette.resume_provider;
                        empty.child(
                            div()
                                .mt(px(12.0))
                                .flex()
                                .items_center()
                                .gap(px(7.0))
                                .child(provider_mark(
                                    provider,
                                    13.0,
                                    provider_color(&theme, provider),
                                ))
                                .child(
                                    div()
                                        .text_size(sp(SMALL_UI_FONT_SIZE))
                                        .text_color(theme.text_secondary)
                                        .child(provider.display_name().to_owned()),
                                ),
                        )
                    })
                    .when(resume_view && !show_loading_state, |empty| {
                        let provider = self.command_palette.resume_provider;
                        empty.child(
                            div()
                                .id("command-palette-resume-provider")
                                .mt(px(12.0))
                                .h(px(28.0))
                                .px(px(9.0))
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .gap(px(7.0))
                                .cursor_default()
                                .hover(|button| button.bg(theme.overlay))
                                .active(|button| button.opacity(0.82))
                                .child(provider_mark(
                                    provider,
                                    13.0,
                                    provider_color(&theme, provider),
                                ))
                                .child(
                                    div()
                                        .text_size(sp(SMALL_UI_FONT_SIZE))
                                        .text_color(theme.text_secondary)
                                        .child(provider.display_name().to_owned()),
                                )
                                .child(icon("icons/chevron-down.svg", 11.0, theme.text_tertiary))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_command_palette_resume_provider_view(cx);
                                    cx.stop_propagation();
                                })),
                        )
                    }),
            );
        } else {
            let now = unix_time();
            let mut previous_section = None;
            for (index, item) in self.command_palette.results.iter().enumerate() {
                let starts_section = previous_section != Some(item.section);
                if starts_section {
                    if item.section.shows_header() {
                        results = results.child(
                            div()
                                .h(px(SECTION_HEADER_HEIGHT))
                                .px(px(9.0))
                                .pt(px(10.0))
                                .flex()
                                .items_center()
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_tertiary)
                                .child(item.section.label()),
                        );
                    }
                    previous_section = Some(item.section);
                }

                let highlighted = index == selected;
                let importing = match &item.action {
                    PaletteAction::ResumeProviderSession(summary) => self
                        .command_palette
                        .provider_session_import
                        .as_ref()
                        .is_some_and(|cursor| same_provider_session(cursor, &summary.cursor)),
                    _ => false,
                };
                let previewable =
                    search_view && matches!(item.action, PaletteAction::SelectTask(_));
                let detail = if previewable {
                    None
                } else if importing {
                    Some(tr!("command_palette.loading_selected_session"))
                } else {
                    item.detail.clone()
                };

                results = results.child(
                    div()
                        .id(SharedString::from(format!("command-palette-row-{index}")))
                        .when(self.command_palette.retained_results, |row| {
                            row.opacity(0.55)
                        })
                        .when(search_view && index > 0, |row| row.mt(px(SEARCH_ROW_GAP)))
                        // The first row's leading space is container padding:
                        // gpui measures scroll content from the first child's
                        // edge, so a margin there would leave the last row
                        // short of the viewport bottom.
                        .when(
                            starts_section && !item.section.shows_header() && index > 0,
                            |row| row.mt(px(SECTION_TOP_MARGIN)),
                        )
                        .h(px(command_palette_row_height(item)))
                        .px(px(11.0))
                        .rounded(px(9.0))
                        .border_1()
                        .border_color(if highlighted && !search_view {
                            theme.border_strong
                        } else {
                            gpui::transparent_black()
                        })
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_default()
                        .when(highlighted, |row| row.bg(theme.overlay_strong))
                        .when(!highlighted, |row| row.hover(|row| row.bg(theme.overlay)))
                        .active(|row| row.opacity(0.82))
                        .when(!search_view, |row| {
                            row.on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                                if *hovering {
                                    this.set_command_palette_selection(index, cx);
                                }
                            }))
                        })
                        .on_click(
                            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                                if previewable && event.click_count() < 2 {
                                    this.set_command_palette_selection(index, cx);
                                    window.focus(&this.command_palette.search.read(cx).focus(), cx);
                                } else {
                                    this.execute_command_palette_selection(Some(index), window, cx);
                                }
                                cx.stop_propagation();
                            }),
                        )
                        .when_some(item.provider, |row, provider| {
                            let color = provider_color(&theme, provider);
                            row.child(
                                div()
                                    .size(px(20.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(if importing {
                                        motion::spin(icon("icons/loader-circle.svg", 16.0, color))
                                    } else {
                                        provider_mark(provider, 16.0, color).into_any_element()
                                    }),
                            )
                        })
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .justify_center()
                                .gap(px(2.0))
                                .when(previewable, |col| col.line_height(sp(18.)))
                                .child(
                                    div()
                                        .min_w_0()
                                        .w_full()
                                        .flex()
                                        .items_baseline()
                                        .gap(px(7.0))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .when(search_view, |title| title.flex_1())
                                                .truncate()
                                                .text_size(sp(14.0))
                                                .font_weight(if highlighted {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    DEFAULT_FONT_WEIGHT
                                                })
                                                .text_color(if highlighted || search_view {
                                                    theme.text
                                                } else {
                                                    theme.text_secondary
                                                })
                                                .child(
                                                    if search_view && !search_query.is_empty() {
                                                        palette_title_text(
                                                            &item.label,
                                                            search_query,
                                                            highlighted,
                                                            window,
                                                            theme,
                                                        )
                                                        .into_any_element()
                                                    } else {
                                                        item.label.clone().into_any_element()
                                                    },
                                                ),
                                        )
                                        .when_some(detail, |row, detail| {
                                            row.child(
                                                div()
                                                    .min_w_0()
                                                    .when(search_view, |detail| {
                                                        detail.flex_none().max_w(px(160.0))
                                                    })
                                                    .truncate()
                                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                                    .text_color(theme.text_tertiary)
                                                    .child(detail),
                                            )
                                        }),
                                )
                                .when(previewable, |column| {
                                    column.child(session_metadata(item, now, theme))
                                }),
                        ),
                );
            }
        }

        let content = if search_view && !show_placeholder_state {
            div()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .child(
                    div()
                        .w(px(sidebar_width))
                        .flex_none()
                        .h_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .relative()
                        .bg(theme.surface.blend(theme.overlay.opacity(0.55)))
                        .border_r_1()
                        .border_color(theme.border)
                        .child(results)
                        .child(scrollbar::vertical(
                            &self.command_palette.scroll,
                            &self.command_palette.results_scrollbar,
                        )),
                )
                .child(self.palette_preview(theme, window, cx))
                .into_any_element()
        } else {
            results.into_any_element()
        };

        let card =
            div()
                .id("command-palette-card")
                .key_context("CommandPalette")
                .tab_group()
                .on_action(cx.listener(|this, _: &NextControl, window, cx| {
                    this.cycle_palette_control(false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &PreviousControl, window, cx| {
                    this.cycle_palette_control(true, window, cx)
                }))
                .on_action(cx.listener(Self::toggle_command_palette_action))
                .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                    this.move_command_palette_selection(1, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| {
                    this.move_command_palette_selection(-1, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectFirst, _, cx| {
                    this.move_command_palette_selection(isize::MIN, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectLast, _, cx| {
                    this.move_command_palette_selection(isize::MAX, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectPageDown, _, cx| {
                    this.move_command_palette_selection(PAGE_STEP, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectPageUp, _, cx| {
                    this.move_command_palette_selection(-PAGE_STEP, cx)
                }))
                .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                    this.execute_command_palette_selection(None, window, cx)
                }))
                .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                    this.dismiss_command_palette(window, cx)
                }))
                .w_full()
                .max_w(px(card_width))
                .h(px(card_height))
                .overflow_hidden()
                .rounded(px(15.0))
                .bg(theme.surface)
                .shadow_xl()
                .relative()
                .flex()
                .flex_col()
                // Keep the gutter outside the scroll viewport, including
                // when the results fill the popup's maximum height.
                .when(!search_view, |card| card.pb(px(RESULTS_BOTTOM_PADDING)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .h(px(SEARCH_ROW_HEIGHT))
                        .px(px(19.0))
                        .gap(px(8.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(theme.border)
                        .text_size(sp(15.5))
                        .text_color(theme.text)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .child(self.command_palette.search.clone()),
                        )
                        .when(search_view, |row| {
                            row.child(self.palette_toolbar(theme, cx))
                        }),
                )
                .child(content)
                .when(search_view, |card| {
                    card.child(self.command_palette.search_footer(theme, window, cx))
                });

        let scrim = if theme.is_dark {
            gpui::hsla(0.0, 0.0, 0.0, 0.26)
        } else {
            gpui::hsla(0.0, 0.0, 0.0, 0.14)
        };
        let layer = div()
            .id("command-palette-layer")
            .absolute()
            .inset_0()
            .occlude()
            .bg(scrim)
            .px(px(24.0))
            .pt(px(top))
            .flex()
            .items_start()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_command_palette(window, cx)),
            )
            .child(card);
        Some(gpui::deferred(layer).with_priority(3).into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::SessionMessageMatch;

    fn started_session(project_id: Uuid, title: &str, timestamp: u64) -> AgentSession {
        let mut session = AgentSession::new(project_id, ProviderKind::Codex);
        session.title = title.into();
        session.push_message(MessageRole::User, "A conversation");
        session.created_at = timestamp;
        session.last_reply_at = None;
        session
    }

    fn search(
        sessions: &[AgentSession],
        projects: &[Project],
        matches: &HashMap<Uuid, SessionMessageMatch>,
        query: &str,
    ) -> Vec<CommandPaletteItem> {
        session_search_results(
            session_search_candidates(sessions, projects, &HistoryQuery::default(), matches),
            query,
            true,
            &mut palette_matcher(),
        )
    }

    fn item(section: PaletteSection, order: usize) -> CommandPaletteItem {
        CommandPaletteItem {
            section,
            label: format!("Item {order}"),
            detail: None,
            provider: None,
            action: match section {
                PaletteSection::Tasks => PaletteAction::SelectTask(Uuid::from_u128(order as u128)),
                PaletteSection::Commands => PaletteAction::OpenSettings,
                PaletteSection::Providers => PaletteAction::ChooseResumeProvider,
                PaletteSection::Sessions => {
                    PaletteAction::ResumeProviderSession(ProviderSessionSummary {
                        cursor: ProviderResumeCursor::Codex {
                            thread_id: order.to_string(),
                        },
                        title: format!("Item {order}"),
                        cwd: PathBuf::new(),
                        created_at: 0,
                        updated_at: 0,
                    })
                }
            },
            content_match: None,
            search_text: String::new(),
            search_aliases: &[],
            order,
            recency: 0,
        }
    }

    #[test]
    fn bookmarks_page_by_message_even_in_a_single_session() {
        let session = started_session(Uuid::nil(), "task", 1);
        let matches = (0..=MAX_TASK_RESULTS)
            .map(|n| SessionMessageMatch {
                message_id: Uuid::new_v4(),
                session_id: session.id,
                source: MessageRole::Assistant,
                snippet: n.to_string(),
            })
            .collect::<Vec<_>>();
        let first = bookmark_page(std::slice::from_ref(&session), &[], &matches, 0);
        assert_eq!(first.len(), MAX_TASK_RESULTS + 1);
        assert_eq!(first.last().unwrap().action, PaletteAction::BookmarkPage(1));
        let second = bookmark_page(&[session], &[], &matches[MAX_TASK_RESULTS..], 1);
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].content_match.as_ref(), matches.last());
        assert_eq!(second[1].action, PaletteAction::BookmarkPage(0));
    }

    #[test]
    fn filter_only_queries_restrict_titles_by_creation_time_and_project() {
        let project = Project::from_path("/work/Raku".into());
        let queries = [
            started_session(project.id, "first", 10),
            started_session(project.id, "second", 20),
            started_session(Uuid::nil(), "other", 1),
        ];
        let scope = HistoryQuery {
            project: Some("raku".into()),
            before: Some(20),
            ..Default::default()
        };
        let candidates = session_search_candidates(&queries, &[project], &scope, &HashMap::new());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].label, "first");
    }

    #[test]
    fn date_range_applies_to_titles_but_keeps_in_range_replies_in_older_sessions() {
        let sessions = [
            started_session(Uuid::nil(), "old with recent reply", 8),
            started_session(Uuid::nil(), "old", 9),
            started_session(Uuid::nil(), "today", 10),
            started_session(Uuid::nil(), "tomorrow", 20),
        ];
        let scope = HistoryQuery {
            since: Some(10),
            before: Some(20),
            ..Default::default()
        };
        let id = sessions[0].id;
        let matches = HashMap::from([(
            id,
            SessionMessageMatch {
                message_id: Uuid::new_v4(),
                session_id: id,
                source: MessageRole::Assistant,
                snippet: "变化".into(),
            },
        )]);
        let rows = session_search_candidates(&sessions, &[], &scope, &matches);
        assert_eq!(
            rows.iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            ["old with recent reply", "today"]
        );
    }

    #[test]
    fn session_search_finds_message_content_when_the_title_does_not_match() {
        let session = started_session(Uuid::nil(), "Native sidebar", 1);
        let matches = HashMap::from([(
            session.id,
            SessionMessageMatch {
                message_id: Uuid::new_v4(),
                session_id: session.id,
                source: MessageRole::Assistant,
                snippet: "SQLite supports 中文检索.".into(),
            },
        )]);
        for query in ["SQLite", "中文检索"] {
            let results = search(std::slice::from_ref(&session), &[], &matches, query);
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].action, PaletteAction::SelectTask(session.id));
            assert_eq!(
                results[0].content_match.as_ref().unwrap().snippet,
                "SQLite supports 中文检索."
            );
        }
    }

    #[test]
    fn session_search_matches_titles_without_searching_project_or_provider_metadata() {
        let project = Project::from_path(PathBuf::from("/work/settings"));
        let mut session = started_session(project.id, "Fix native sidebar", 1);
        session.model = Some("unique-model-name".into());
        session.workspace = SessionWorkspace::NewWorktree {
            base_branch: Some("unique-branch-name".into()),
        };
        let projects = [project];
        let sessions = [session];
        let matches = HashMap::new();
        let results = search(&sessions, &projects, &matches, "native sidebar");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].detail.as_deref(), Some("settings"));
        for query in [
            "settings",
            "codex",
            "unique-model-name",
            "unique-branch-name",
            "open project",
            "new task",
        ] {
            assert!(
                search(&sessions, &projects, &matches, query).is_empty(),
                "metadata or command matched {query}"
            );
        }
    }

    #[test]
    fn empty_search_lists_recent_started_sessions_without_stale_excerpts() {
        let project = Uuid::nil();
        let mut older = started_session(project, "First conversation", 10);
        older.last_reply_at = Some(30);
        let mut newer = started_session(project, "Second conversation", 20);
        newer.updated_at = 1_000;
        let draft = AgentSession::new(project, ProviderKind::Codex);
        let matches = HashMap::from([(
            older.id,
            SessionMessageMatch {
                message_id: Uuid::new_v4(),
                session_id: older.id,
                source: MessageRole::User,
                snippet: "An old query".into(),
            },
        )]);
        let expected = [older.id, newer.id];
        let results = search(&[newer, older, draft], &[], &matches, "  ");
        assert_eq!(
            results
                .iter()
                .map(|item| match item.action {
                    PaletteAction::SelectTask(id) => id,
                    _ => panic!("session search returned a command"),
                })
                .collect::<Vec<_>>(),
            expected
        );
        assert!(results.iter().all(|item| item.content_match.is_none()));
    }

    #[test]
    fn obsolete_content_matches_do_not_keep_unrelated_sessions_in_results() {
        let session = started_session(Uuid::nil(), "Native sidebar", 1);
        let matches = HashMap::from([(
            session.id,
            SessionMessageMatch {
                message_id: Uuid::new_v4(),
                session_id: session.id,
                source: MessageRole::User,
                snippet: "An obsolete excerpt".into(),
            },
        )]);
        let results = session_search_results(
            session_search_candidates(&[session], &[], &HistoryQuery::default(), &matches),
            "SQLite",
            false,
            &mut palette_matcher(),
        );
        assert!(results.is_empty());
    }

    #[test]
    fn title_substring_matches_outrank_newer_content_only_matches() {
        let project = Uuid::nil();
        let title_hit = started_session(project, "评估道歉信写得怎么样", 10);
        let content_only_newer = started_session(project, "黄仁勋事件走向及英伟达股价影响", 100);
        let content_only_older = started_session(project, "英伟达股价相关新闻跟进", 50);
        let assistant_only = started_session(project, "市场复盘", 200);
        let fuzzy_title_only = started_session(project, "一道令人遗憾的致歉声明", 300);

        let matches = HashMap::from([
            (
                title_hit.id,
                SessionMessageMatch {
                    message_id: Uuid::new_v4(),
                    session_id: title_hit.id,
                    source: MessageRole::User,
                    snippet: "你觉得这封道歉信写得怎么样？".into(),
                },
            ),
            (
                content_only_newer.id,
                SessionMessageMatch {
                    message_id: Uuid::new_v4(),
                    session_id: content_only_newer.id,
                    source: MessageRole::User,
                    snippet: "…公开 **道歉** 后的股价表现…".into(),
                },
            ),
            (
                content_only_older.id,
                SessionMessageMatch {
                    message_id: Uuid::new_v4(),
                    session_id: content_only_older.id,
                    source: MessageRole::User,
                    snippet: "…让他做个大道歉…".into(),
                },
            ),
            (
                assistant_only.id,
                SessionMessageMatch {
                    message_id: Uuid::new_v4(),
                    session_id: assistant_only.id,
                    source: MessageRole::Assistant,
                    snippet: "…官方发布了 **道歉** 声明…".into(),
                },
            ),
        ]);

        let results = search(
            &[
                fuzzy_title_only.clone(),
                assistant_only.clone(),
                content_only_older.clone(),
                content_only_newer.clone(),
                title_hit.clone(),
            ],
            &[],
            &matches,
            "道歉",
        );
        let ids = results
            .iter()
            .map(|item| match item.action {
                PaletteAction::SelectTask(id) => id,
                _ => panic!("expected task result"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                title_hit.id,
                content_only_newer.id,
                content_only_older.id,
                assistant_only.id,
                fuzzy_title_only.id,
            ]
        );
    }

    #[test]
    fn highlight_ranges_cover_multi_term_cjk_and_ascii_matches() {
        let text = "Fix Native sidebar 评估道歉信";
        let ranges = find_highlight_ranges(text, "native 道歉");
        let matched = ranges
            .into_iter()
            .map(|range| &text[range])
            .collect::<Vec<_>>();
        assert_eq!(matched, vec!["Native", "道歉"]);
    }

    #[test]
    fn provider_session_identity_uses_provider_and_native_id() {
        let listed = ProviderResumeCursor::Claude {
            session_id: "11111111-1111-4111-8111-111111111111".into(),
            resume_at: None,
        };
        let imported = ProviderResumeCursor::Claude {
            session_id: "11111111-1111-4111-8111-111111111111".into(),
            resume_at: Some("native-message".into()),
        };
        let other = ProviderResumeCursor::Codex {
            thread_id: "11111111-1111-4111-8111-111111111111".into(),
        };
        assert!(same_provider_session(&listed, &imported));
        assert!(!same_provider_session(&listed, &other));
    }

    #[test]
    fn flat_search_scroll_indexes_have_no_section_headers() {
        let tasks = [
            item(PaletteSection::Tasks, 0),
            item(PaletteSection::Tasks, 1),
        ];
        assert_eq!(palette_scroll_index(&tasks, 0), 0);
        assert_eq!(palette_scroll_index(&tasks, 1), 1);
        let resume = [
            item(PaletteSection::Providers, 0),
            item(PaletteSection::Sessions, 1),
        ];
        assert_eq!(palette_scroll_index(&resume, 0), 0);
        assert_eq!(palette_scroll_index(&resume, 1), 2);
    }

    #[test]
    fn arrows_wrap_while_page_and_boundary_keys_clamp() {
        assert_eq!(next_selection_index(0, 5, -1), Some(4));
        assert_eq!(next_selection_index(4, 5, 1), Some(0));
        assert_eq!(next_selection_index(3, 5, PAGE_STEP), Some(4));
        assert_eq!(next_selection_index(1, 5, -PAGE_STEP), Some(0));
        assert_eq!(next_selection_index(2, 5, isize::MIN), Some(0));
        assert_eq!(next_selection_index(2, 5, isize::MAX), Some(4));
        assert_eq!(next_selection_index(0, 0, 1), None);
    }

    #[test]
    fn no_results_appears_only_after_background_search_settles() {
        assert!(!should_show_command_palette_empty_state(0, true));
        assert!(should_show_command_palette_empty_state(0, false));
        assert!(!should_show_command_palette_empty_state(1, false));
        assert!(should_keep_previous_command_palette_results(0, true, 1));
        assert!(!should_keep_previous_command_palette_results(0, false, 1));
        assert!(!should_keep_previous_command_palette_results(1, true, 1));
    }

    #[test]
    fn message_matches_use_the_same_height_as_title_matches() {
        let mut excerpt = item(PaletteSection::Tasks, 1);
        excerpt.content_match = Some(SessionMessageMatch {
            message_id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            source: MessageRole::User,
            snippet: "Matched phrase".into(),
        });
        let items = [item(PaletteSection::Tasks, 0), excerpt];
        assert_eq!(
            command_palette_results_height(&items, false),
            SECTION_TOP_MARGIN + SESSION_ROW_HEIGHT * 2.0
        );
        assert_eq!(
            command_palette_results_height(&[], true),
            EMPTY_RESULTS_HEIGHT
        );
        let resume = [
            item(PaletteSection::Providers, 0),
            item(PaletteSection::Sessions, 1),
        ];
        assert_eq!(
            command_palette_results_height(&resume, false),
            SECTION_TOP_MARGIN + SECTION_HEADER_HEIGHT + RESULT_ROW_HEIGHT * 2.0
        );
    }

    #[test]
    fn render_reads_only_the_cached_result_snapshot() {
        let source = include_str!("./command_palette.rs");
        let start = source
            .find("\n    pub(super) fn render_command_palette(")
            .expect("render function must exist");
        let end = source[start..]
            .find("\n#[cfg(test)]")
            .map(|offset| start + offset)
            .expect("test module marker must exist");
        let render = &source[start..end];
        for forbidden in [
            "refresh_command_palette_results(",
            "session_search_candidates(",
            "session_search_results(",
            "session_message_search(",
            "background_executor(",
            "std::fs",
            "Command::new",
            "read_dir",
        ] {
            assert!(
                !render.contains(forbidden),
                "search render must not call `{forbidden}`"
            );
        }
    }

    #[test]
    fn command_aliases_do_not_cross_match_unrelated_queries() {
        let new_group_chat = CommandPaletteItem {
            section: PaletteSection::Commands,
            label: "New Group Chat".into(),
            detail: None,
            provider: None,
            action: PaletteAction::NewGroupChat,
            content_match: None,
            search_text: "New Group Chat".into(),
            search_aliases: &["group chat", "group", "agents", "members", "multi", "team"],
            order: 0,
            recency: 0,
        };

        let mut matcher = palette_matcher();
        assert!(
            session_search_results(vec![new_group_chat.clone()], "google", true, &mut matcher)
                .is_empty()
        );

        for query in ["group chat", "team", "agents", "grp"] {
            let results =
                session_search_results(vec![new_group_chat.clone()], query, true, &mut matcher);
            assert_eq!(
                results.len(),
                1,
                "expected query `{query}` to match New Group Chat"
            );
            assert_eq!(results[0].action, PaletteAction::NewGroupChat);
        }
    }
}
