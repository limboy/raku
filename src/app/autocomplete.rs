//! The composer's autocompletion popup: `/` commands, prompts, and skills,
//! and `@` references. Quick Entry draws the same popup over its own indexes.
//!
//! The popup is a pure view over prefetched data. Command and file indexes are
//! discovered on the background executor into `QueryCache`s and mirrored into
//! plain fields the frame reads; the filter over them is memoized per
//! keystroke, so a caret blink re-renders the popup without re-fuzzy-matching
//! the workspace.
//!
//! Keys follow the model picker's split: the composer keeps real focus the
//! whole time and the popup's selection is only drawn. While the popup is
//! open the composer card declares the `ComposerAutocomplete` key context, and
//! `up`/`down`/`enter`/`tab`/`escape` reach it as actions that outrank the
//! field's own bindings; when it closes the context disappears and `enter`
//! submits again.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    Anchor, App, Bounds, Font, KeyBinding, Pixels, StyledText, TextRun, anchored, deferred,
};
use nucleo_matcher::Matcher;

use crate::composer_complete::{
    self, FILE_INDEX_CAP, FileEntry, PromptToken, PromptTokenKind, Scored, SlashCommand, Trigger,
    TriggerKind, highlight_byte_ranges,
};
use crate::ui::menu::{ConfirmEntry, DismissMenu, SelectNextEntry, SelectPreviousEntry};

use super::composer::next_picker_highlight;
use super::*;

/// Key context the composer card declares while the popup is open.
const AUTOCOMPLETE_CONTEXT: &str = "ComposerAutocomplete > TextInput";
const AUTOCOMPLETE_LOADING_CONTEXT: &str = "ComposerAutocompleteLoading > TextInput";

/// Skills an `@` query may add ahead of the file list, so a path query still
/// sees its files.
const MENTION_SKILL_CAP: usize = 5;

/// Tallest the popup grows before its rows scroll.
pub(super) const AUTOCOMPLETE_MAX_HEIGHT: f32 = 302.0;

/// The character that opened `kind`'s popup, which an accepted row keeps.
fn trigger_sigil(kind: TriggerKind) -> char {
    match kind {
        TriggerKind::Command => '/',
        TriggerKind::File => '@',
    }
}

/// What a slash-command scan was made for: provider, project root, and CLI
/// override.
pub(super) type SlashCommandKey = (ProviderKind, PathBuf, Option<String>);

pub(super) struct FileIndex {
    pub(super) entries: Arc<Vec<FileEntry>>,
    links: Arc<md::file_links::FileLinks>,
}

/// Bind the popup's keys. Must run after [`crate::input::init`]: `enter` and
/// the arrows tie with the field's own bindings at the `ComposerInput` depth,
/// and the tie goes to whichever was registered last.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", SelectNextEntry, Some(AUTOCOMPLETE_CONTEXT)),
        KeyBinding::new("up", SelectPreviousEntry, Some(AUTOCOMPLETE_CONTEXT)),
        // The field binds the emacs spelling of the arrows too; while the
        // popup owns them they must move the highlight, not the caret.
        KeyBinding::new("ctrl-n", SelectNextEntry, Some(AUTOCOMPLETE_CONTEXT)),
        KeyBinding::new("ctrl-p", SelectPreviousEntry, Some(AUTOCOMPLETE_CONTEXT)),
        KeyBinding::new("enter", ConfirmEntry, Some(AUTOCOMPLETE_CONTEXT)),
        KeyBinding::new("tab", ConfirmEntry, Some(AUTOCOMPLETE_CONTEXT)),
        KeyBinding::new("escape", DismissMenu, Some(AUTOCOMPLETE_CONTEXT)),
        KeyBinding::new("escape", DismissMenu, Some(AUTOCOMPLETE_LOADING_CONTEXT)),
    ]);
}

pub(super) enum AutocompleteRow {
    /// An open browser or terminal surface in the active task's right panel,
    /// offered by `@` for one-time snapshot capture.
    Surface(Scored<SurfaceMention>),
    /// A subagent the task's agent can delegate to, offered by `@` ahead of
    /// files.
    Agent(Scored<crate::model::SubagentToolAgent>),
    Command(Scored<SlashCommand>),
    File(Scored<FileEntry>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SurfaceMentionKind {
    Browser,
    Terminal,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SurfaceMention {
    pub(super) kind: SurfaceMentionKind,
    pub(super) name: String,
    pub(super) description: String,
}

impl AutocompleteRow {
    fn group(&self) -> u8 {
        match self {
            Self::Command(scored) => scored.item.composer_group(),
            Self::Surface(_) => 3,
            Self::Agent(_) => 4,
            Self::File(_) => 5,
        }
    }

    fn group_label(&self) -> String {
        match self {
            Self::Command(scored) => scored.item.composer_group_label(),
            Self::Surface(_) => tr!("composer.surfaces"),
            Self::Agent(_) => tr!("composer.agents"),
            Self::File(_) => tr!("composer.files"),
        }
    }

    /// The text accepting this row inserts, trailing space included, and the
    /// atomic token at its start that remembers what was picked, spelled with
    /// the sigil it was picked under. `None` for a surface, which attaches a
    /// snapshot instead.
    pub(super) fn completion(&self, kind: TriggerKind) -> Option<(String, PromptToken)> {
        let (text, kind, name) = match self {
            Self::Surface(_) => return None,
            Self::Command(scored) => (
                composer_complete::command_composer_text(&scored.item, trigger_sigil(kind)),
                composer_complete::command_token_kind(&scored.item),
                scored.item.name.clone(),
            ),
            Self::File(scored) => (
                format!("@{}", scored.item.path),
                PromptTokenKind::File,
                scored.item.path.clone(),
            ),
            Self::Agent(scored) => (
                format!("@{}", scored.item.name),
                PromptTokenKind::Agent,
                scored.item.name.clone(),
            ),
        };
        let token = PromptToken {
            start: 0,
            end: text.len(),
            kind,
            name,
        };
        Some((format!("{text} "), token))
    }
}

fn filter_surface_mentions(
    has_browser: bool,
    has_terminal: bool,
    query: &str,
    matcher: &mut Matcher,
) -> Vec<Scored<SurfaceMention>> {
    use nucleo_matcher::Utf32Str;
    use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};

    let mut candidates = Vec::new();
    if has_browser {
        candidates.push(SurfaceMention {
            kind: SurfaceMentionKind::Browser,
            name: "browser".to_owned(),
            description: tr!("composer.browser_snapshot_description"),
        });
    }
    if has_terminal {
        candidates.push(SurfaceMention {
            kind: SurfaceMentionKind::Terminal,
            name: "terminal".to_owned(),
            description: tr!("composer.terminal_snapshot_description"),
        });
    }
    let query = query.trim();
    if query.is_empty() {
        return candidates
            .into_iter()
            .map(|item| Scored {
                item,
                positions: Vec::new(),
            })
            .collect();
    }
    let pattern = Pattern::new(
        query,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let mut utf32 = Vec::new();
    let mut matches = Vec::new();
    for item in candidates {
        let mut indices = Vec::new();
        let hay = Utf32Str::new(&item.name, &mut utf32);
        if let Some(score) = pattern.indices(hay, matcher, &mut indices) {
            indices.sort_unstable();
            indices.dedup();
            matches.push((
                score,
                Scored {
                    item,
                    positions: indices,
                },
            ));
        }
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0));
    matches.into_iter().map(|(_, s)| s).collect()
}

fn autocomplete_scroll_index(rows: &[AutocompleteRow], index: usize) -> usize {
    let mut previous = None;
    let headers = rows
        .iter()
        .take(index + 1)
        .filter(|row| {
            let group = row.group();
            let starts = previous != Some(group);
            previous = Some(group);
            starts
        })
        .count();
    index + headers
}

/// Filter results for one (kind, query, source index) — the popup's rows are
/// recomputed on a keystroke, not on every frame the caret blinks.
struct ResultsMemo {
    kind: TriggerKind,
    query: String,
    /// `Rc::as_ptr` identity of the source index the rows were filtered from.
    source: usize,
    rows: Rc<Vec<AutocompleteRow>>,
}

/// Cross-frame state for the popup. All interior-mutable: the render path
/// reconciles it from `&self`, the same way the transcript anchors do.
pub(super) struct AutocompleteUi {
    /// The trigger as of the last frame, for detecting query/site changes.
    token: RefCell<Option<Trigger>>,
    /// Keyboard cursor over the filtered rows: the popup opens with the first
    /// row selected, and every token change snaps back to it so the best
    /// match is always the one `enter` takes. Clamped to the list at use.
    highlight: Cell<usize>,
    /// Escape pressed on the current token; cleared the moment it changes.
    dismissed: Cell<bool>,
    scroll: ScrollHandle,
    /// The composer card's bounds as of the last frame, recorded by a probe,
    /// so the popup can anchor above the card at the card's own width.
    card_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    results: RefCell<Option<ResultsMemo>>,
    matcher: RefCell<Matcher>,
}

impl AutocompleteUi {
    pub(super) fn new() -> Self {
        Self {
            token: RefCell::new(None),
            highlight: Cell::new(0),
            dismissed: Cell::new(false),
            scroll: ScrollHandle::new(),
            card_bounds: Rc::new(Cell::new(None)),
            results: RefCell::new(None),
            matcher: RefCell::new(composer_complete::matcher()),
        }
    }

    /// The cell the composer card's bounds probe writes into.
    pub(super) fn card_bounds_cell(&self) -> Rc<Cell<Option<Bounds<Pixels>>>> {
        self.card_bounds.clone()
    }

    /// Whether an autocomplete trigger (actionable or loading) is active and
    /// not dismissed.
    pub(super) fn is_open(&self) -> bool {
        self.token.borrow().is_some() && !self.dismissed.get()
    }
}

impl Raku {
    /// Keep the composer's inline argument hint in step with its text and
    /// the command index: `/release ` shows the skill's `argument-hint` after
    /// the caret until an argument is typed. Runs on an edit or an index
    /// change, never on a frame; the field draws the hint only while its text
    /// still matches, so a missed sync degrades to no hint, not a wrong one.
    pub(super) fn sync_composer_argument_hint(&mut self, cx: &mut Context<Self>) {
        let prompt = self.composer.read(cx).content(cx);
        let hint = composer_complete::inline_argument_hint(prompt, &self.slash_command_index).map(
            |hint| {
                (
                    SharedString::from(prompt.to_owned()),
                    SharedString::from(hint.to_owned()),
                )
            },
        );
        self.composer
            .update(cx, |composer, cx| composer.set_trailing_hint(hint, cx));
    }

    /// Refresh the drawn command and file indexes for the selected session.
    ///
    /// A cache hit lands immediately; a miss starts discovery on the
    /// background executor and re-runs this when it arrives. Nothing here may
    /// touch the filesystem directly.
    pub(super) fn refresh_composer_sources(&mut self, cx: &mut Context<Self>) {
        self.refresh_composer_indexes(cx);
        // A command typed before its index landed gets its hint now.
        self.sync_composer_argument_hint(cx);
    }

    fn refresh_composer_indexes(&mut self, cx: &mut Context<Self>) {
        let Some(project_path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            self.slash_command_index = Rc::new(Vec::new());
            self.slash_command_index_key = None;
            self.slash_command_index_loading = false;
            self.mention_file_index = Arc::new(Vec::new());
            self.mention_file_index_path = None;
            self.mention_file_index_loading = false;
            self.markdown_file_links = None;
            return;
        };
        let provider = self
            .selected_session()
            .map(|session| session.provider)
            .unwrap_or_else(|| self.state.new_session_provider(self.state.selected_project));
        let reported = self
            .selected_session()
            .map(|session| session.available_commands.clone())
            .unwrap_or_default();
        let binary_override = self.state.provider_binary_overrides.get(&provider).cloned();

        let command_key = (provider, project_path.clone(), binary_override.clone());
        match self.slash_commands.read(&command_key) {
            Query::Ready(commands) => {
                let mut index = composer_complete::merge_reported_commands(&commands, &reported);
                index.extend(self.agent_slash_commands(&index));
                self.slash_command_index = Rc::new(index);
                self.slash_command_index_key = Some(command_key);
                self.slash_command_index_loading = false;
            }
            Query::Pending => {
                self.slash_command_index_loading = true;
                // A scan for this exact key is in flight; anything drawn
                // meanwhile must not be another provider's list.
                if self.slash_command_index_key.as_ref() != Some(&command_key) {
                    self.slash_command_index = Rc::new(Vec::new());
                    self.slash_command_index_key = None;
                }
            }
            Query::Missing(token) => {
                self.slash_command_index_loading = true;
                if self.slash_command_index_key.as_ref() != Some(&command_key) {
                    self.slash_command_index = Rc::new(Vec::new());
                    self.slash_command_index_key = None;
                }
                self.fetch_slash_commands(command_key, token, cx);
            }
        }

        match self.mention_files.read(&project_path) {
            Query::Ready(files) => {
                let changed = !Arc::ptr_eq(&self.mention_file_index, &files.entries)
                    || self.mention_file_index_path.as_ref() != Some(&project_path);
                self.mention_file_index = files.entries.clone();
                self.markdown_file_links = Some(files.links.clone());
                self.mention_file_index_path = Some(project_path);
                self.mention_file_index_loading = false;
                if changed && self.right_panel.read(cx).has_active_files_filter(cx) {
                    self.sync_right_panel_files_filter(cx);
                }
            }
            Query::Pending => {
                self.mention_file_index_loading = true;
                if self.mention_file_index_path.as_ref() != Some(&project_path) {
                    self.mention_file_index = Arc::new(Vec::new());
                    self.mention_file_index_path = None;
                    self.markdown_file_links = None;
                }
            }
            Query::Missing(token) => {
                self.mention_file_index_loading = true;
                if self.mention_file_index_path.as_ref() != Some(&project_path) {
                    self.mention_file_index = Arc::new(Vec::new());
                    self.mention_file_index_path = None;
                    self.markdown_file_links = None;
                }
                self.fetch_project_files(project_path, token, cx);
            }
        }
    }

    /// Discover `key`'s commands off the UI thread. Landing them refreshes the
    /// main composer and notifies, which Quick Entry observes for its own key.
    pub(super) fn fetch_slash_commands(
        &self,
        key: SlashCommandKey,
        token: FetchToken<SlashCommandKey>,
        cx: &mut Context<Self>,
    ) {
        let (provider, project_root, binary_override) = key;
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let commands = cx
                .background_executor()
                .spawn(async move {
                    match workspace.request(
                        raku_client::WorkspaceOperation::DiscoverSlashCommands {
                            provider,
                            project_root,
                            binary_override,
                        },
                    ) {
                        Ok(raku_client::WorkspaceResult::SlashCommands { commands }) => commands,
                        Ok(_) | Err(_) => Vec::new(),
                    }
                })
                .await;
            raku.update(cx, |raku, cx| {
                if raku.slash_commands.fulfill(token, commands) {
                    raku.refresh_composer_sources(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// List `path`'s files off the UI thread; see [`Self::fetch_slash_commands`].
    pub(super) fn fetch_project_files(
        &self,
        path: PathBuf,
        token: FetchToken<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let files = cx
                .background_executor()
                .spawn(async move {
                    let entries =
                        match workspace.request(raku_client::WorkspaceOperation::ListProjectFiles {
                            root: path.clone(),
                            cap: FILE_INDEX_CAP,
                        }) {
                            Ok(raku_client::WorkspaceResult::ProjectFiles { entries }) => entries,
                            Ok(_) | Err(_) => Vec::new(),
                        };
                    let links = Arc::new(md::file_links::FileLinks::new(
                        &path,
                        entries
                            .iter()
                            .filter(|entry| !entry.is_dir)
                            .map(|entry| entry.path.as_str()),
                    ));
                    FileIndex {
                        entries: Arc::new(entries),
                        links,
                    }
                })
                .await;
            raku.update(cx, |raku, cx| {
                if raku.mention_files.fulfill(token, files) {
                    raku.refresh_composer_sources(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Invalidate and re-request both indexes for the selected workspace.
    pub(super) fn invalidate_composer_sources(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        {
            let provider = self
                .selected_session()
                .map(|session| session.provider)
                .unwrap_or_else(|| self.state.new_session_provider(self.state.selected_project));
            let binary_override = self.state.provider_binary_overrides.get(&provider).cloned();
            self.slash_commands
                .invalidate(&(provider, path.clone(), binary_override));
            self.mention_files.invalidate(&path);
        }
        self.refresh_composer_sources(cx);
    }

    /// The trigger under the composer's caret, reconciled with the popup's
    /// cross-frame state. `None` while the composer is unfocused, the token is
    /// dismissed, or there is nothing to complete.
    fn composer_trigger(&self, window: &Window, cx: &App) -> Option<Trigger> {
        let input = self.composer.read(cx);
        let trigger = input
            .focus()
            .is_focused(window)
            .then(|| open_trigger(input.content(cx), input.cursor(cx), input.atoms(cx)))
            .flatten();
        self.composer_autocomplete.reconcile(trigger)
    }

    /// Whether `@` offers agents: the selected task's own agent has the
    /// `subagent` tool. A subagent or side chat does not.
    fn composer_offers_subagents(&self) -> bool {
        self.selected_session()
            .is_some_and(|session| !session.is_child())
    }

    /// The agents `@` offers: a group's own members, or the agents a task
    /// may delegate to.
    fn composer_agents(&self) -> Vec<crate::model::SubagentToolAgent> {
        let Some(session) = self.selected_session() else {
            return Vec::new();
        };
        if let Some(group) = session.group_chat.as_ref() {
            return group
                .active_members()
                .map(|member| crate::model::SubagentToolAgent {
                    name: member.name().to_owned(),
                    description: member.agent.description.clone(),
                })
                .collect();
        }
        if !self.composer_offers_subagents() {
            return Vec::new();
        }
        self.subagent_tool_agents(session.provider)
    }

    pub(super) fn composer_prompt_tokens(
        &self,
        prompt: &str,
        tokens: &[PromptToken],
    ) -> Vec<PromptToken> {
        let agents = self.composer_agents();
        composer_complete::reference_tokens(
            prompt,
            tokens,
            &self.slash_command_index,
            &self.mention_file_index,
            &agents,
        )
    }

    /// Drop memoized rows after the agent list changed.
    pub(super) fn invalidate_agent_completions(&self) {
        self.composer_autocomplete.clear_results();
    }

    fn autocomplete_rows(&self, trigger: &Trigger, cx: &App) -> Rc<Vec<AutocompleteRow>> {
        // A group has no provider of its own, so no provider commands.
        if trigger.kind == TriggerKind::Command
            && self.selected_session().is_some_and(AgentSession::is_group)
        {
            return Rc::new(Vec::new());
        }
        let panel = self.right_panel.read(cx);
        let group = self
            .selected_session()
            .filter(|session| session.is_group())
            .map(|session| session.id);
        self.composer_autocomplete.rows(
            trigger,
            &AutocompleteSources {
                commands: &self.slash_command_index,
                files: &self.mention_file_index,
                has_browser: panel.has_open_browser(),
                has_terminal: panel.has_open_terminal(),
                agents_key: (self.composer_offers_subagents(), group),
                agents: &|| self.composer_agents(),
            },
        )
    }

    pub(super) fn move_autocomplete_highlight(
        &mut self,
        key: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self.composer_trigger(window, cx) else {
            return;
        };
        let rows = self.autocomplete_rows(&trigger, cx);
        if self.composer_autocomplete.move_highlight(&rows, key) {
            cx.notify();
        }
    }

    /// Insert the chosen row over the trigger token. `index` comes from a
    /// click; `None` is the keyboard path, which takes the drawn cursor and
    /// defaults to the first row so `enter` works the moment the popup opens.
    pub(super) fn accept_autocomplete(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self.composer_trigger(window, cx) else {
            return;
        };
        let rows = self.autocomplete_rows(&trigger, cx);
        let index = index.unwrap_or_else(|| self.composer_autocomplete.highlighted(&rows));
        let Some(row) = rows.get(index) else {
            return;
        };
        if let AutocompleteRow::Surface(scored) = row {
            let kind = scored.item.kind;
            self.composer.update(cx, |input, cx| {
                input.replace_range(trigger.range.clone(), "", cx);
            });
            self.attach_surface_snapshot_from_mention(kind, cx);
            cx.notify();
            return;
        }
        // `/compact` runs immediately when the provider takes no focus text:
        // the typed trigger token is removed so the popup and its text
        // disappear with the command. A provider that accepts a `[focus]`
        // gets the command inserted like any other, so the hint it shows can
        // actually be typed; `enter` then compacts with or without it.
        if let AutocompleteRow::Command(scored) = row
            && scored.item.scope == composer_complete::CommandScope::Builtin
            && scored.item.name == "compact"
            && scored.item.argument_hint.is_none()
        {
            self.composer.update(cx, |input, cx| {
                input.replace_range(trigger.range.clone(), "", cx);
            });
            if let Some(session_id) = self.selected_session().map(|session| session.id) {
                self.request_session_compaction(session_id, None, cx);
            }
            return;
        }
        let Some((insert, token)) = row.completion(trigger.kind) else {
            return;
        };
        if token.kind == PromptTokenKind::Command {
            let mut submission = self.composer.read(cx).content(cx).to_owned();
            submission.replace_range(trigger.range.clone(), &insert);
            if self.execute_local_composer_command(&submission, cx) {
                return;
            }
        }
        self.composer.update(cx, |input, cx| {
            input.insert_atom(trigger.range.clone(), &insert, token, cx);
        });
        cx.notify();
    }

    fn attach_surface_snapshot_from_mention(
        &mut self,
        kind: SurfaceMentionKind,
        cx: &mut Context<Self>,
    ) {
        match kind {
            SurfaceMentionKind::Browser => {
                let Some((tab_id, browser)) = self.right_panel.read(cx).preferred_browser() else {
                    return;
                };
                let draft_owner = self.selected_composer_draft_key();
                let task = browser.update(cx, |view, cx| view.capture_dom_snapshot(400, cx));
                cx.spawn(async move |raku, cx| {
                    let result = task.await;
                    let _ = raku.update(cx, |raku, cx| match result {
                        Ok(snap) => {
                            let label = if snap.title.trim().is_empty() {
                                snap.url.clone()
                            } else {
                                snap.title.clone()
                            };
                            let header =
                                format!("Browser snapshot (tab_id={tab_id}, url={})", snap.url);
                            let body =
                                crate::model::format_untrusted_surface_block(&header, &snap.tree);
                            let origin = super::composer::surface_origin_from_url(&snap.url);
                            raku.stage_named_text_snippet_for_draft(
                                draft_owner,
                                format!("browser: {label}"),
                                body,
                                Some(ComposerSurfaceSource::Browser { tab_id, origin }),
                                cx,
                            );
                        }
                        Err(err) => {
                            raku.show_toast(err);
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            SurfaceMentionKind::Terminal => {
                let Some((terminal_id, terminal)) = self.right_panel.read(cx).preferred_terminal()
                else {
                    return;
                };
                let Some((cwd, text)) = terminal
                    .read(cx)
                    .read_bounded_screen_tail(200, crate::model::SURFACE_REPORT_TAIL_CHARS)
                else {
                    self.show_toast(tr!("terminal.starting"));
                    cx.notify();
                    return;
                };
                let header = format!(
                    "Terminal snapshot (terminal_id={}, cwd={})",
                    terminal_id,
                    cwd.display()
                );
                let body = crate::model::format_untrusted_surface_block(&header, &text);
                self.stage_named_text_snippet_with_surface(
                    "terminal snapshot".to_owned(),
                    body,
                    Some(ComposerSurfaceSource::Terminal { terminal_id }),
                    cx,
                );
            }
        }
    }

    pub(super) fn dismiss_autocomplete(&mut self, cx: &mut Context<Self>) {
        self.composer_autocomplete.dismiss();
        cx.notify();
    }

    /// The popup, anchored above the composer card, or `None` when idle.
    ///
    /// Reads only the prefetched indexes — discovery never runs on a frame.
    pub(super) fn render_composer_autocomplete(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyElement, bool)> {
        let trigger = self.composer_trigger(window, cx)?;
        let rows = self.autocomplete_rows(&trigger, cx);
        let loading = match trigger.kind {
            TriggerKind::Command => self.slash_command_index_loading,
            TriggerKind::File => self.mention_file_index_loading,
        };
        if rows.is_empty() && !loading {
            return None;
        }
        // The probe records during paint, so the first frame a composer ever
        // draws has no bounds yet; the popup appears one frame later.
        let card_bounds = self.composer_autocomplete.card_bounds.get()?;
        let theme = Theme::current(cx);
        let weak = cx.entity().downgrade();
        let list = self.composer_autocomplete.render_list(
            &rows,
            trigger.kind,
            &theme,
            window,
            Rc::new(move |index, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.accept_autocomplete(Some(index), window, cx);
                });
            }),
        );

        Some((
            deferred(
                anchored()
                    .position(point(card_bounds.origin.x, card_bounds.origin.y - px(6.0)))
                    .anchor(Anchor::BottomLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .child(
                        autocomplete_popup(
                            list,
                            self.composer_focus(cx),
                            &theme,
                            cx.listener(|this, _, _, cx| {
                                this.dismiss_autocomplete(cx);
                            }),
                        )
                        .w(card_bounds.size.width)
                        .max_h(px(AUTOCOMPLETE_MAX_HEIGHT)),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
            !rows.is_empty(),
        ))
    }
}

/// What accepting a row by click runs, given the row's index.
pub(super) type AcceptRow = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// The prefetched data one popup completes from.
pub(super) struct AutocompleteSources<'a> {
    pub(super) commands: &'a Rc<Vec<SlashCommand>>,
    pub(super) files: &'a Arc<Vec<FileEntry>>,
    pub(super) has_browser: bool,
    pub(super) has_terminal: bool,
    /// Changes when `agents` would answer for a different kind of task.
    pub(super) agents_key: (bool, Option<Uuid>),
    /// Only called when the rows are recomputed.
    pub(super) agents: &'a dyn Fn() -> Vec<crate::model::SubagentToolAgent>,
}

/// The trigger under the caret, unless it touches an accepted token: that one
/// is finished, and a caret resting against it must not reopen the popup.
pub(super) fn open_trigger(text: &str, cursor: usize, atoms: &[PromptToken]) -> Option<Trigger> {
    composer_complete::detect_trigger(text, cursor).filter(|trigger| {
        !atoms
            .iter()
            .any(|atom| atom.start < trigger.range.end && trigger.range.start < atom.end)
    })
}

impl AutocompleteUi {
    /// Fold this frame's trigger into the cross-frame state. `None` while the
    /// token is dismissed or there is nothing to complete.
    pub(super) fn reconcile(&self, trigger: Option<Trigger>) -> Option<Trigger> {
        if *self.token.borrow() != trigger {
            *self.token.borrow_mut() = trigger.clone();
            // A different token renumbers the rows: the keyboard cursor and a
            // standing dismissal both describe the previous list.
            self.highlight.set(0);
            self.dismissed.set(false);
            self.scroll.scroll_to_item(0);
        }
        trigger.filter(|_| !self.dismissed.get())
    }

    pub(super) fn dismiss(&self) {
        self.dismissed.set(true);
    }

    /// Drop memoized rows whose agents may have changed.
    pub(super) fn clear_results(&self) {
        self.results.borrow_mut().take();
    }

    /// The filtered rows for `trigger`, shared by the popup body, the keyboard
    /// cursor and `enter` so an index always means the same row everywhere.
    pub(super) fn rows(
        &self,
        trigger: &Trigger,
        sources: &AutocompleteSources,
    ) -> Rc<Vec<AutocompleteRow>> {
        let source = match trigger.kind {
            TriggerKind::Command => Rc::as_ptr(sources.commands) as usize,
            TriggerKind::File => {
                use std::hash::{Hash as _, Hasher as _};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                (Arc::as_ptr(sources.files) as usize).hash(&mut hasher);
                // `@` offers skills too, and their scan can land later.
                (Rc::as_ptr(sources.commands) as usize).hash(&mut hasher);
                sources.has_browser.hash(&mut hasher);
                sources.has_terminal.hash(&mut hasher);
                sources.agents_key.hash(&mut hasher);
                hasher.finish() as usize
            }
        };
        {
            let memo = self.results.borrow();
            if let Some(memo) = memo.as_ref().filter(|memo| {
                memo.kind == trigger.kind && memo.query == trigger.query && memo.source == source
            }) {
                return memo.rows.clone();
            }
        }
        let mut matcher = self.matcher.borrow_mut();
        let rows = match trigger.kind {
            TriggerKind::Command => {
                composer_complete::filter_commands(sources.commands, &trigger.query, &mut matcher)
                    .into_iter()
                    .map(AutocompleteRow::Command)
                    .collect::<Vec<_>>()
            }
            TriggerKind::File => {
                // Reached on a keystroke, not a frame: the rows are memoized.
                let surfaces = filter_surface_mentions(
                    sources.has_browser,
                    sources.has_terminal,
                    &trigger.query,
                    &mut matcher,
                );
                let agents = (sources.agents)();
                let skills = composer_complete::filter_skills(sources.commands, &trigger.query);
                surfaces
                    .into_iter()
                    .map(AutocompleteRow::Surface)
                    .chain(
                        composer_complete::filter_subagents(&agents, &trigger.query, &mut matcher)
                            .into_iter()
                            .map(AutocompleteRow::Agent),
                    )
                    .chain(
                        skills
                            .into_iter()
                            .take(MENTION_SKILL_CAP)
                            .map(AutocompleteRow::Command),
                    )
                    .chain(
                        composer_complete::filter_files(
                            sources.files,
                            &trigger.query,
                            &mut matcher,
                        )
                        .into_iter()
                        .map(AutocompleteRow::File),
                    )
                    .collect()
            }
        };
        let rows = Rc::new(rows);
        *self.results.borrow_mut() = Some(ResultsMemo {
            kind: trigger.kind,
            query: trigger.query.clone(),
            source,
            rows: rows.clone(),
        });
        rows
    }

    /// The row the keyboard cursor is on.
    pub(super) fn highlighted(&self, rows: &[AutocompleteRow]) -> usize {
        self.highlight.get().min(rows.len().saturating_sub(1))
    }

    /// Move the keyboard cursor; returns whether there was a row to move to.
    pub(super) fn move_highlight(&self, rows: &[AutocompleteRow], key: &str) -> bool {
        let Some(next) = next_picker_highlight(Some(self.highlighted(rows)), rows.len(), key)
        else {
            return false;
        };
        self.highlight.set(next);
        self.scroll
            .scroll_to_item(autocomplete_scroll_index(rows, next));
        true
    }

    /// The popup's scrolling body: grouped rows, or a loading line while the
    /// index is still on its way.
    pub(super) fn render_list(
        &self,
        rows: &[AutocompleteRow],
        kind: TriggerKind,
        theme: &Theme,
        window: &Window,
        on_accept: AcceptRow,
    ) -> AnyElement {
        let highlight = self.highlighted(rows);
        let mut list = div()
            .id("composer-autocomplete-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p(px(4.0));
        if rows.is_empty() {
            list = list.child(
                div()
                    .h(px(30.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_tertiary)
                    .child(crate::ui::motion::spin(icon(
                        "icons/loader-circle.svg",
                        12.0,
                        theme.text_tertiary,
                    )))
                    .child(tr!("composer.loading_suggestions")),
            );
        } else {
            let sigil = trigger_sigil(kind);
            let mut previous_group = None;
            for (index, row) in rows.iter().enumerate() {
                let group = row.group();
                if previous_group != Some(group) {
                    list = list.child(
                        div()
                            .px(px(8.0))
                            .py(px(5.0))
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_tertiary)
                            .child(row.group_label()),
                    );
                }
                previous_group = Some(group);
                list = list.child(render_autocomplete_row(
                    index,
                    row,
                    sigil,
                    highlight,
                    theme,
                    window,
                    on_accept.clone(),
                ));
            }
        }
        list.into_any_element()
    }
}

fn render_autocomplete_row(
    index: usize,
    row: &AutocompleteRow,
    sigil: char,
    highlight: usize,
    theme: &Theme,
    window: &Window,
    on_accept: AcceptRow,
) -> AnyElement {
    let highlighted = highlight == index;
    let mut font = window.text_style().font();
    font.weight = DEFAULT_FONT_WEIGHT;
    let base = div()
        .id(index)
        .h(px(30.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .cursor_default()
        .when(highlighted, |element| element.bg(theme.overlay_strong))
        .hover(|element| element.bg(theme.overlay))
        .on_click(move |_, window, cx| on_accept(index, window, cx));
    match row {
        AutocompleteRow::Surface(scored) => {
            let surface = &scored.item;
            let icon_path = match surface.kind {
                SurfaceMentionKind::Browser => "icons/globe.svg",
                SurfaceMentionKind::Terminal => "icons/terminal.svg",
            };
            let label = format!("@{}", surface.name);
            let name_ranges = highlight_byte_ranges(&surface.name, &scored.positions, 0)
                .into_iter()
                .map(|range| range.start + 1..range.end + 1)
                .collect();
            let mut name_font = font.clone();
            name_font.weight = FontWeight::MEDIUM;
            base.child(icon(icon_path, 13.0, theme.text_tertiary))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(220.0))
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .child(matched_text(
                            label,
                            name_ranges,
                            theme.text,
                            theme.accent,
                            name_font,
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text_tertiary)
                        .child(SharedString::from(surface.description.clone())),
                )
                .into_any_element()
        }
        AutocompleteRow::Command(scored) => {
            let command = &scored.item;
            let composer_text = composer_complete::command_composer_text(command, sigil);
            let icon_path = if command.scope == composer_complete::CommandScope::Skill {
                "icons/sparkle.svg"
            } else {
                "icons/command.svg"
            };
            // Positions index the bare name; the drawn sigil shifts every
            // byte range right by one.
            let name_ranges = highlight_byte_ranges(&command.name, &scored.positions, 0)
                .into_iter()
                .map(|range| range.start + 1..range.end + 1)
                .collect();
            let mut name_font = font.clone();
            name_font.weight = FontWeight::MEDIUM;
            base.child(icon(icon_path, 12.0, theme.text_tertiary))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(260.0))
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .child(matched_text(
                            composer_text,
                            name_ranges,
                            theme.text,
                            theme.accent,
                            name_font,
                        )),
                )
                // Provider-reported hints can be a whole usage line; cap
                // and truncate so the description stays on the row.
                .when_some(command.argument_hint.clone(), |element, hint| {
                    element.child(
                        div()
                            .flex_shrink(1.0)
                            .min_w_0()
                            .max_w(px(180.0))
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_ghost)
                            .child(hint),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text_tertiary)
                        .child(SharedString::from(command.description.clone())),
                )
                .into_any_element()
        }
        AutocompleteRow::Agent(scored) => {
            let agent = &scored.item;
            let mut name_font = font.clone();
            name_font.weight = FontWeight::MEDIUM;
            base.child(icon("icons/bot.svg", 13.0, theme.text_tertiary))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(220.0))
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .child(matched_text(
                            agent.name.clone(),
                            highlight_byte_ranges(&agent.name, &scored.positions, 0),
                            theme.text,
                            theme.accent,
                            name_font,
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text_tertiary)
                        .child(SharedString::from(single_line_label(&agent.description))),
                )
                .into_any_element()
        }
        AutocompleteRow::File(scored) => {
            let file = &scored.item;
            // The row draws basename then directory, but the positions
            // index the full path — each segment recovers its own ranges.
            // A directory's trailing slash stays with the basename, so a
            // match on it still paints.
            let trimmed_len = file.path.trim_end_matches('/').len();
            let name_start = file.path[..trimmed_len]
                .rfind('/')
                .map_or(0, |index| index + 1);
            let name = &file.path[name_start..];
            let parent = &file.path[..name_start.saturating_sub(1)];
            let name_char_offset = file.path[..name_start].chars().count();
            let icon_path = if file.is_dir {
                "icons/folder.svg"
            } else {
                super::right_panel::file_icon_for_path(&file.path)
            };
            base.child(icon(icon_path, 13.0, theme.text_tertiary))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(300.0))
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .child(matched_text(
                            name.to_owned(),
                            highlight_byte_ranges(name, &scored.positions, name_char_offset),
                            theme.text,
                            theme.accent,
                            font.clone(),
                        )),
                )
                .when(!parent.is_empty(), |element| {
                    element.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .child(matched_text(
                                parent.to_owned(),
                                highlight_byte_ranges(parent, &scored.positions, 0),
                                theme.text_ghost,
                                theme.accent,
                                font,
                            )),
                    )
                })
                .into_any_element()
        }
    }
}

/// Text with the fuzzy-matched byte ranges lifted to the accent colour and a
/// semibold weight, the runs tiling the string exactly. `ranges` are sorted
/// and non-overlapping, as [`highlight_byte_ranges`] returns them.
fn matched_text(
    text: String,
    ranges: Vec<std::ops::Range<usize>>,
    base_color: Hsla,
    accent: Hsla,
    font: Font,
) -> StyledText {
    // A step above either base weight in these rows — regular file paths and
    // medium command names both read as "a bit bolder", not shouting.
    let mut accent_font = font.clone();
    accent_font.weight = FontWeight::SEMIBOLD;
    let run = |len: usize, font: Font, color: Hsla| TextRun {
        len,
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let mut runs = Vec::new();
    let mut cursor = 0;
    for range in ranges {
        if range.start > cursor {
            runs.push(run(range.start - cursor, font.clone(), base_color));
        }
        runs.push(run(range.len(), accent_font.clone(), accent));
        cursor = range.end;
    }
    if cursor < text.len() {
        runs.push(run(text.len() - cursor, font.clone(), base_color));
    }
    StyledText::new(text).with_runs(runs)
}

/// The floating container for the autocomplete popup.
///
/// The popup floats above `composer_card`, so a press inside it lands outside
/// both the card and the input field, firing their capture-phase
/// `on_mouse_down_out` blur handlers. Restoring the composer's focus in the
/// bubble pass keeps the popup open across mouse-down and lets the row's
/// `on_click` run on mouse-up while the composer is still focused.
fn autocomplete_popup_shell(
    composer_focus: FocusHandle,
    on_mouse_down_out: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .occlude()
        .on_mouse_down_out(on_mouse_down_out)
        .on_any_mouse_down(move |_, window, cx| {
            if !window.default_prevented() {
                window.focus(&composer_focus, cx);
                window.prevent_default();
            }
        })
}

/// The popup's framed surface around `list`; the caller sizes and places it.
pub(super) fn autocomplete_popup(
    list: AnyElement,
    composer_focus: FocusHandle,
    theme: &Theme,
    on_mouse_down_out: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> Div {
    autocomplete_popup_shell(composer_focus, on_mouse_down_out)
        .rounded(px(11.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.menu)
        .shadow_lg()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(list)
}

/// The probe recording the composer card's bounds for the popup's anchor.
/// `inset_0` so it reports the border box, not the padded content box.
pub(super) fn composer_card_bounds_probe(
    cell: Rc<Cell<Option<Bounds<Pixels>>>>,
) -> impl IntoElement {
    canvas(
        move |bounds: Bounds<Pixels>, _, _| cell.set(Some(bounds)),
        |_, _, _, _| (),
    )
    .absolute()
    .inset_0()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyboard_reveal_accounts_for_group_headers() {
        let commands = [
            SlashCommand {
                name: "compact".into(),
                description: String::new(),
                scope: composer_complete::CommandScope::Builtin,
                argument_hint: None,
                template: None,
            },
            SlashCommand {
                name: "deploy".into(),
                description: String::new(),
                scope: composer_complete::CommandScope::Skill,
                argument_hint: None,
                template: None,
            },
        ];
        let rows = commands
            .into_iter()
            .map(|item| {
                AutocompleteRow::Command(Scored {
                    item,
                    positions: Vec::new(),
                })
            })
            .chain(std::iter::once(AutocompleteRow::File(Scored {
                item: FileEntry {
                    path: "src/lib.rs".into(),
                    is_dir: false,
                },
                positions: Vec::new(),
            })))
            .collect::<Vec<_>>();
        assert_eq!(autocomplete_scroll_index(&rows, 0), 1);
        assert_eq!(autocomplete_scroll_index(&rows, 1), 3);
        assert_eq!(autocomplete_scroll_index(&rows, 2), 5);
    }

    #[test]
    fn skills_that_land_while_a_mention_is_open_join_its_rows() {
        let ui = AutocompleteUi::new();
        let trigger = composer_complete::detect_trigger("@dep", 4).unwrap();
        let files = Arc::new(Vec::new());
        let rows = |commands: &Rc<Vec<SlashCommand>>| {
            ui.rows(
                &trigger,
                &AutocompleteSources {
                    commands,
                    files: &files,
                    has_browser: false,
                    has_terminal: false,
                    agents_key: (false, None),
                    agents: &Vec::new,
                },
            )
        };
        let loading = Rc::new(Vec::new());
        assert!(rows(&loading).is_empty());

        let landed = Rc::new(vec![SlashCommand {
            name: "deploy".into(),
            description: String::new(),
            scope: composer_complete::CommandScope::Skill,
            argument_hint: None,
            template: None,
        }]);
        assert_eq!(rows(&landed).len(), 1);
    }

    /// The popup renders on every keystroke frame; discovery walks the
    /// filesystem and forks subprocesses. The two must never meet: everything
    /// the render path shows comes from the prefetched indexes.
    #[test]
    fn surface_mentions_depend_on_open_tabs_and_fuzzy_match() {
        let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
        assert!(filter_surface_mentions(false, false, "", &mut matcher).is_empty());

        let both = filter_surface_mentions(true, true, "", &mut matcher);
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].item.name, "browser");
        assert_eq!(both[1].item.name, "terminal");

        let filtered = filter_surface_mentions(true, true, "term", &mut matcher);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].item.kind, SurfaceMentionKind::Terminal);
    }

    #[test]
    fn the_autocomplete_render_path_does_no_filesystem_work() {
        let source = include_str!("./autocomplete.rs");
        let start = source
            .find("\n    fn composer_trigger(")
            .expect("composer_trigger must exist");
        let end = source
            .find("\n/// The probe recording")
            .expect("probe marker must exist");
        let render_paths = &source[start..end];
        for forbidden in [
            "discover_slash_commands(",
            "list_project_files(",
            "std::fs",
            "Command::new",
            "read_dir",
        ] {
            assert!(
                !render_paths.contains(forbidden),
                "the render path must not call `{forbidden}`; \
                 discovery belongs in refresh_composer_sources"
            );
        }
    }

    #[gpui::test]
    fn clicking_autocomplete_row_keeps_composer_focused_and_accepts(cx: &mut gpui::TestAppContext) {
        use super::super::composer::composer_card;
        use crate::input::ComposerInput;
        use gpui::{Context, Entity, FocusHandle, Modifiers, MouseButton, Render, Window};

        struct Harness {
            composer: Entity<ComposerInput>,
            transcript: FocusHandle,
            dismissed: bool,
            card_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
            accepted: Option<String>,
        }

        impl Harness {
            fn trigger(&self, window: &Window, cx: &App) -> Option<Trigger> {
                if self.dismissed {
                    return None;
                }
                let input = self.composer.read(cx);
                if !input.focus().is_focused(window) {
                    return None;
                }
                composer_complete::detect_trigger(input.content(cx), input.cursor(cx))
            }
        }

        impl Render for Harness {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let focus = self.composer.read(cx).focus();
                let popup = self
                    .trigger(window, cx)
                    .and_then(|_| self.card_bounds.get())
                    .map(|bounds| {
                        deferred(
                            anchored()
                                .position(point(bounds.origin.x, bounds.origin.y - px(6.0)))
                                .anchor(Anchor::BottomLeft)
                                .child(
                                    autocomplete_popup_shell(
                                        focus.clone(),
                                        cx.listener(|this, _, _, cx| {
                                            this.dismissed = true;
                                            cx.notify();
                                        }),
                                    )
                                    .w(bounds.size.width)
                                    .p(px(4.0))
                                    .child(
                                        div().id("row-0").h(px(30.0)).on_click(cx.listener(
                                            |this, _, window, cx| {
                                                let Some(trigger) = this.trigger(window, cx) else {
                                                    return;
                                                };
                                                let path = "References/video.mp4";
                                                let insert = format!("@{path} ");
                                                this.composer.update(cx, |input, cx| {
                                                    input.replace_range(
                                                        trigger.range.clone(),
                                                        &insert,
                                                        cx,
                                                    );
                                                });
                                                this.accepted = Some(path.to_owned());
                                                cx.notify();
                                            },
                                        )),
                                    ),
                                ),
                        )
                        .with_priority(1)
                    });

                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .p(px(20.0))
                    .child(div().flex_1().track_focus(&self.transcript))
                    .child(
                        composer_card(focus, &self.transcript)
                            .relative()
                            .w(px(300.0))
                            .p(px(10.0))
                            .child(composer_card_bounds_probe(self.card_bounds.clone()))
                            .children(popup)
                            .child(self.composer.clone()),
                    )
            }
        }

        cx.update(crate::input::init);
        let (view, cx) = cx.add_window_view(|window, cx| Harness {
            composer: cx.new(|cx| ComposerInput::new(window, cx)),
            transcript: cx.focus_handle(),
            dismissed: false,
            card_bounds: Rc::new(Cell::new(None)),
            accepted: None,
        });
        let (field, transcript) = cx.read_entity(&view, |view, cx| {
            (view.composer.read(cx).focus(), view.transcript.clone())
        });
        cx.update(|window, cx| {
            window.focus(&field, cx);
            view.update(cx, |this, cx| {
                this.composer.update(cx, |input, cx| {
                    input.set_content("@Ref", cx);
                });
            });
        });
        // Two frames: frame 1 records card_bounds, frame 2 paints the popup.
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        let card_bounds = cx
            .read_entity(&view, |view, _| view.card_bounds.get())
            .expect("card bounds recorded");
        let row_point = point(
            card_bounds.origin.x + px(40.0),
            card_bounds.origin.y - px(20.0),
        );

        // Pressing down inside the popup must keep focus on the composer so a
        // frame rendered before mouse-up does not close the popup.
        cx.simulate_mouse_down(row_point, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert!(cx.update(|window, _| field.is_focused(window)));
        assert!(cx.read_entity(&view, |view, _| !view.dismissed));

        cx.simulate_mouse_up(row_point, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |view, _| view.accepted.clone()),
            Some("References/video.mp4".to_owned())
        );
        assert_eq!(
            cx.read_entity(&view, |view, cx| view
                .composer
                .read(cx)
                .content(cx)
                .to_owned()),
            "@References/video.mp4 "
        );
        assert!(cx.update(|window, _| field.is_focused(window)));

        // Reopen and verify clicking outside both the card and popup still
        // dismisses the popup and blurs the composer.
        cx.update(|_, cx| {
            view.update(cx, |this, cx| {
                this.composer.update(cx, |input, cx| {
                    input.set_content("@Ref", cx);
                });
            });
        });
        cx.run_until_parked();
        cx.simulate_click(point(px(5.0), px(5.0)), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.read_entity(&view, |view, _| view.dismissed));
        assert!(cx.update(|window, _| !field.is_focused(window)));
        assert!(cx.update(|window, _| transcript.is_focused(window)));
    }
}
