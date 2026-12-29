//! Floating Quick Entry prompt window, triggered system-wide via a global
//! macOS hotkey (or in-app via Command Palette / menu).
//!
//! Starts on the project and model last picked here (at first, "No project"),
//! lets the user switch either inline, dispatches in the background on `Enter`,
//! and opens the created task in Raku's main window on `⌘Enter`.
//!
//! The prompt completes `/` commands and `@` references as the main composer
//! does, from indexes of the project and provider picked here.

use std::cell::RefCell;

use gpui::{
    Anchor, AnyElement, App, Bounds, Context, Entity, FocusHandle, IntoElement, KeyBinding,
    MouseButton, ParentElement, Render, Styled, WeakEntity, Window, WindowBackgroundAppearance,
    WindowBounds, WindowHandle, WindowKind, WindowOptions, actions, anchored, deferred, div, point,
    px, size,
};
use raku_client::persistence::QuickEntryShortcut;
use raku_input::SubmitSteer;
use raku_ui::ui::ActivationExt as _;
use raku_ui::ui::menu::{MenuAlign, scrollable_dropdown_menu_with_priority};

use super::autocomplete::{
    AUTOCOMPLETE_MAX_HEIGHT, AutocompleteRow, AutocompleteSources, AutocompleteUi, SlashCommandKey,
    autocomplete_popup, open_trigger,
};
use super::composer::{composer_preparing_action, composer_send_action};
use super::model_picker::{
    ModelPicker, ModelPickerActions, available as model_provider_available, grouped_models,
    picker_has_no_providers, render_model_picker_panel,
};
use super::settings::refresh_app_menus;
use super::*;
use crate::composer_complete::{
    self, CommandScope, PromptToken, PromptTokenKind, Trigger, TriggerKind,
};
use crate::ui::menu::{ConfirmEntry, DismissMenu, SelectNextEntry, SelectPreviousEntry};

const QUICK_ENTRY_WIDTH: f32 = 580.0;
const QUICK_ENTRY_HEIGHT: f32 = 244.0;
const QUICK_ENTRY_TOP_RATIO: f32 = 0.22;
const QUICK_ENTRY_RADIUS: f32 = 14.0;
const QUICK_ENTRY_INNER_RADIUS: f32 = 13.0;
const PROJECT_MENU_WIDTH: f32 = 220.0;
const QUICK_ENTRY_MODEL_PICKER_MAX_HEIGHT: f32 = 184.0;
/// Space between the autocomplete popup and the panel's edges.
const AUTOCOMPLETE_MARGIN: f32 = 8.0;
/// Space between the autocomplete popup and the line being typed.
const AUTOCOMPLETE_GAP: f32 = 4.0;

actions!(
    raku_quick_entry,
    [QuickEntryDismiss, QuickEntryFocusNext, QuickEntryFocusPrev]
);

pub fn init_quick_entry_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", QuickEntryDismiss, Some("QuickEntry")),
        KeyBinding::new("tab", QuickEntryFocusNext, Some("QuickEntry")),
        KeyBinding::new("shift-tab", QuickEntryFocusPrev, Some("QuickEntry")),
    ]);
}

/// Point the `ToggleQuickEntry` key binding at `shortcut`, replacing the one for
/// `previous`. Native menu items take their key equivalent from the keymap, so
/// rebuild the menus afterwards. While the global hotkey is registered it
/// consumes the chord before the app sees it, so the two never both fire.
fn bind_quick_entry_shortcut(
    previous: Option<QuickEntryShortcut>,
    shortcut: QuickEntryShortcut,
    cx: &mut App,
) {
    if let Some(keystroke) = previous.and_then(QuickEntryShortcut::keystroke) {
        let action = gpui::Action::name(&crate::ToggleQuickEntry);
        cx.bind_keys([KeyBinding::new(
            keystroke,
            gpui::Unbind(action.into()),
            None,
        )]);
    }
    if let Some(keystroke) = shortcut.keystroke() {
        cx.bind_keys([KeyBinding::new(keystroke, crate::ToggleQuickEntry, None)]);
    }
}

/// Request payload produced by Quick Entry when the user submits a prompt.
#[derive(Clone, Debug)]
struct QuickEntrySubmission {
    prompt: String,
    tokens: Vec<PromptToken>,
    /// The commands `prompt` was written against, which expand its templates.
    commands: Rc<Vec<SlashCommand>>,
    project_id: Option<Uuid>,
    model: Option<(ProviderKind, Option<String>)>,
    open_main_window: bool,
}

/// Outcome of dispatching a Quick Entry submission from the workspace.
enum QuickEntryDispatch {
    /// Submitted synchronously (project-bound task).
    Completed,
    /// Projectless workspace creation is running in the background and will
    /// call back into `QuickEntryWindow::finish_submit` / `fail_submit`.
    Pending,
}

/// What the prompt completes from: prefetched for the picked project and
/// provider, and only read by a frame.
#[derive(Default)]
struct QuickEntrySources {
    commands: Rc<Vec<SlashCommand>>,
    commands_key: Option<SlashCommandKey>,
    /// The scan `commands` was filtered from, so an unchanged one is kept.
    discovered: Option<Arc<Vec<SlashCommand>>>,
    commands_loading: bool,
    files: Arc<Vec<FileEntry>>,
    files_root: Option<PathBuf>,
    files_loading: bool,
}

/// Reusable floating Quick Entry window. Kept alive and hidden between
/// invocations so reopening is immediate.
pub(super) struct QuickEntryWindow {
    workspace: Option<WeakEntity<Raku>>,
    input: Entity<TextInput>,
    selected_project: Option<Uuid>,
    selected_model: Option<(ProviderKind, Option<String>)>,
    project_menu: ContextMenuHandle,
    model_menu: ContextMenuHandle,
    model_picker: ModelPicker,
    model_search: Entity<TextInput>,
    model_picker_empty_focus: FocusHandle,
    autocomplete: AutocompleteUi,
    sources: QuickEntrySources,
    root_focus: FocusHandle,
    send_focus: FocusHandle,
    visible: bool,
    submitting: bool,
    /// A send held until the first command scan lands, and whether it opens
    /// the main window. `submitting` is set while one is held.
    held_send: Option<bool>,
    /// Where the popup was last placed, and for what.
    placed: RefCell<Option<(Trigger, (Pixels, Pixels))>>,
    error_message: Option<String>,
}

impl QuickEntryWindow {
    fn upgrade_workspace(&self) -> Option<Entity<Raku>> {
        self.workspace.as_ref().and_then(WeakEntity::upgrade)
    }

    fn new(workspace: Entity<Raku>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_rem_size(px(raku_client::persistence::DEFAULT_UI_FONT_SIZE));
        let preference = workspace.read(cx).state.theme;
        crate::theme::apply_theme_preference(preference, window, cx);
        crate::platform::configure_quick_entry_window(window);
        crate::platform::reposition_quick_entry_window(
            window,
            QUICK_ENTRY_WIDTH,
            QUICK_ENTRY_HEIGHT,
            QUICK_ENTRY_TOP_RATIO,
        );
        crate::platform::configure_window_mouse_tracking(window, cx);

        // Keep the floating window warm across closes.
        let this_weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = this_weak.update(cx, |this, cx| {
                this.visible = false;
                this.close_menus(window, cx);
                cx.notify();
            });
            crate::platform::hide_quick_entry_window(window);
            false
        });

        let input = cx.new(|cx| {
            let mut field = TextInput::new(window, cx)
                .multi_line()
                .submit_on_enter()
                .prompt_tokens()
                .tab_index(0)
                .auto_height_within(px(88.0), px(140.0))
                .placeholder(tr!("quick_entry.placeholder"));
            field.set_padding_x(px(16.0));
            field.set_auto_height_text_size(px(14.5), cx);
            field
        });
        let input_focus = input.read(cx).focus();

        cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Submit(_) => {
                this.submit(false, window, cx);
            }
            InputEvent::Edited => {
                if this.error_message.is_some() {
                    this.error_message = None;
                }
                this.sync_argument_hint(cx);
                cx.notify();
            }
            _ => {}
        })
        .detach();

        let model_search = cx.new(|cx| {
            TextInput::new(window, cx)
                .clear_on_escape()
                .keep_focus_on_outside_click()
                .placeholder(tr!("input.search_models"))
        });

        cx.subscribe(&model_search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Edited) {
                this.sync_model_picker(true, cx);
                cx.notify();
            }
        })
        .detach();

        cx.observe_in(&workspace, window, |this, workspace, window, cx| {
            // Drop stale project selection if that project was removed.
            this.selected_project = this
                .selected_project
                .filter(|id| project_selectable(&workspace.read(cx).state, *id));
            // A scan still running when the window hid must land here too, or
            // the next open would take it for one in flight.
            if this.visible || this.sources.commands_loading || this.sources.files_loading {
                this.refresh_sources(false, cx);
            }
            this.release_held_send(window, cx);
            if this.visible {
                if this.model_menu.is_open() {
                    this.sync_model_picker(false, cx);
                }
                cx.notify();
            }
        })
        .detach();

        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.visible && !this.submitting {
                this.dismiss(window, cx);
            }
        })
        .detach();

        let project_menu = ContextMenuHandle::new(cx).on_toggle({
            let input_focus = input_focus.clone();
            move |open, window, cx| {
                if !open {
                    window.focus(&input_focus, cx);
                }
            }
        });
        let toggle_weak = cx.entity().downgrade();
        let model_menu = ContextMenuHandle::new(cx).on_toggle({
            let input_focus = input_focus.clone();
            move |open, window, cx| {
                let _ = toggle_weak.update(cx, |this, cx| {
                    if open {
                        if let Some(workspace) = this.upgrade_workspace() {
                            workspace.update(cx, |raku, _| {
                                for kind in ProviderKind::ALL {
                                    if raku.provider_probe(kind).is_some_and(|probe| {
                                        model_provider_available(
                                            probe,
                                            &raku.state.disabled_providers,
                                            None,
                                        )
                                    }) {
                                        raku.refresh_provider_model_discovery(kind);
                                    }
                                }
                            });
                        }
                        this.model_search.update(cx, |input, cx| input.clear(cx));
                        this.sync_model_picker(true, cx);
                    } else {
                        window.focus(&input_focus, cx);
                    }
                    cx.notify();
                });
                if open {
                    let weak = toggle_weak.clone();
                    window.on_next_frame(move |window, _| {
                        window.on_next_frame(move |window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                if !this.model_menu.is_open() {
                                    return;
                                }
                                let focus = if this.model_picker_has_no_providers(cx) {
                                    this.model_picker_empty_focus.clone()
                                } else {
                                    this.model_search.read(cx).focus_handle(cx)
                                };
                                window.focus(&focus, cx);
                            });
                        });
                    });
                }
            }
        });
        let root_focus = cx.focus_handle();
        let send_focus = cx.focus_handle().tab_index(0).tab_stop(true);
        let model_picker_empty_focus = cx.focus_handle();

        let (selected_project, selected_model) =
            remembered_quick_entry_choices(&workspace.read(cx).state);

        let mut this = Self {
            workspace: Some(workspace.downgrade()),
            input,
            selected_project,
            selected_model,
            project_menu,
            model_menu,
            model_picker: ModelPicker::default(),
            model_search,
            model_picker_empty_focus,
            autocomplete: AutocompleteUi::new(),
            sources: QuickEntrySources::default(),
            root_focus,
            send_focus,
            visible: true,
            submitting: false,
            held_send: None,
            placed: RefCell::new(None),
            error_message: None,
        };
        this.refresh_sources(false, cx);
        this.focus_input(window, cx);
        crate::platform::show_quick_entry_window(window);
        this
    }

    fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.upgrade_workspace() {
            let preference = workspace.read(cx).state.theme;
            crate::theme::apply_theme_preference(preference, window, cx);
        }
        self.input.update(cx, |input, cx| {
            input.set_placeholder(tr!("quick_entry.placeholder"), cx);
        });
        self.model_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.search_models"), cx);
        });
        self.error_message = None;
        self.visible = true;
        // Commands, files, and agents may all have changed while hidden.
        self.autocomplete.clear_results();
        self.refresh_sources(true, cx);
        self.close_menus(window, cx);
        crate::platform::reposition_quick_entry_window(
            window,
            QUICK_ENTRY_WIDTH,
            QUICK_ENTRY_HEIGHT,
            QUICK_ENTRY_TOP_RATIO,
        );
        crate::platform::show_quick_entry_window(window);
        self.focus_input(window, cx);
        cx.notify();
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = false;
        self.error_message = None;
        self.close_menus(window, cx);
        crate::platform::hide_quick_entry_window(window);
        cx.notify();
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible && window.is_window_active() {
            self.dismiss(window, cx);
        } else {
            self.show(window, cx);
        }
    }

    fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.input.read(cx).focus();
        window.focus(&focus, cx);
    }

    fn close_menus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.project_menu.is_open() {
            self.project_menu.close(window, cx);
        }
        if self.model_menu.is_open() {
            self.model_menu.close(window, cx);
        }
    }

    fn dismiss_action(
        &mut self,
        _: &QuickEntryDismiss,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.project_menu.is_open() || self.model_menu.is_open() {
            self.close_menus(window, cx);
            self.focus_input(window, cx);
            return;
        }
        if self.held_send.take().is_some() {
            // Nothing has left yet, so the prompt goes back to editing.
            self.submitting = false;
            cx.notify();
            return;
        }
        if self.submitting {
            return;
        }
        self.dismiss(window, cx);
    }

    fn finish_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.clear(cx));
        self.submitting = false;
        self.error_message = None;
        self.visible = false;
        self.close_menus(window, cx);
        crate::platform::hide_quick_entry_window(window);
        cx.notify();
    }

    fn fail_submit(&mut self, message: String, window: &mut Window, cx: &mut Context<Self>) {
        self.submitting = false;
        self.error_message = Some(message);
        if !self.visible {
            self.visible = true;
            crate::platform::show_quick_entry_window(window);
        }
        self.focus_input(window, cx);
        cx.notify();
    }

    fn submit(&mut self, open_main_window: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitting {
            return;
        }
        if !self.has_sendable_prompt(cx) {
            return;
        }
        if self.needs_pending_commands(cx) {
            self.held_send = Some(open_main_window);
            self.submitting = true;
            self.error_message = None;
            cx.notify();
            return;
        }
        let (prompt, tokens) = self.prompt_and_tokens(cx);
        let submission = QuickEntrySubmission {
            prompt,
            tokens,
            commands: self.sources.commands.clone(),
            project_id: self.selected_project,
            model: self.selected_model.clone(),
            open_main_window,
        };
        let Some(workspace) = self.upgrade_workspace() else {
            return;
        };
        let quick_entry_window = window.window_handle().downcast::<QuickEntryWindow>();
        let result = workspace.update(cx, |raku, cx| {
            raku.dispatch_quick_entry(submission, quick_entry_window, cx)
        });
        match result {
            Ok(QuickEntryDispatch::Completed) => {
                self.finish_submit(window, cx);
            }
            Ok(QuickEntryDispatch::Pending) => {
                // Keep the prompt intact until the daemon confirms the
                // projectless workspace was created.
                self.submitting = true;
                self.error_message = None;
                cx.notify();
            }
            Err(message) => {
                self.fail_submit(message, window, cx);
            }
        }
    }

    /// Whether the prompt names something only the running command scan can
    /// resolve: sent now, a template would reach its provider as `/name`.
    fn needs_pending_commands(&self, cx: &App) -> bool {
        if !self.sources.commands_loading || self.sources.discovered.is_some() {
            return false;
        }
        let (prompt, tokens) = self.trimmed_prompt(cx);
        raku_protocol::composer::typed_prompt_ranges(prompt)
            .into_iter()
            .any(|range| {
                &prompt[range.clone()] != "/plan"
                    && !tokens.iter().any(|token| {
                        token.start < range.end
                            && range.start < token.end
                            && token.kind != PromptTokenKind::Command
                    })
            })
    }

    /// Send a held prompt once the commands it was waiting for are known.
    fn release_held_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.held_send.is_none() || self.needs_pending_commands(cx) {
            return;
        }
        if let Some(open_main_window) = self.held_send.take() {
            self.submitting = false;
            self.submit(open_main_window, window, cx);
            cx.notify();
        }
    }

    fn project_label(&self, cx: &App) -> String {
        let Some(project_id) = self.selected_project else {
            return tr!("project.no_project_name");
        };
        self.upgrade_workspace()
            .and_then(|workspace| {
                workspace
                    .read(cx)
                    .state
                    .projects
                    .iter()
                    .find(|project| project.id == project_id)
                    .map(Project::display_name)
            })
            .unwrap_or_else(|| tr!("project.no_project_name"))
    }

    fn render_project_selector(&self, cx: &mut Context<Self>) -> AnyElement {
        let selected_project = self.selected_project;
        let label = self.project_label(cx);
        let workspace = self.workspace.clone();
        let this = cx.entity().downgrade();
        let chip = MenuChip::new("quick-entry-project")
            .outlined()
            .selected(self.project_menu.is_open())
            .label(label);
        scrollable_dropdown_menu_with_priority(
            chip,
            "quick-entry-project-menu",
            &self.project_menu,
            MenuAlign::AboveLeft,
            2,
            px(PROJECT_MENU_WIDTH),
            move |cx| {
                let mut items = Vec::new();
                let this_none = this.clone();
                items.push(
                    MenuItem::new(tr!("project.no_project_name"), move |_, cx| {
                        let _ = this_none.update(cx, |view, cx| {
                            view.choose_project(None, cx);
                        });
                    })
                    .selected(selected_project.is_none()),
                );
                if let Some(workspace) = workspace.as_ref().and_then(WeakEntity::upgrade) {
                    let state = &workspace.read(cx).state;
                    let mut projects: Vec<(Uuid, String)> = state
                        .projects
                        .iter()
                        .filter(|project| {
                            !project.is_projectless()
                                && !state.removed_project_ids.contains(&project.id)
                        })
                        .map(|project| (project.id, project.display_name()))
                        .collect();
                    projects.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
                    for (project_id, name) in projects {
                        let this_pick = this.clone();
                        items.push(
                            MenuItem::new(name, move |_, cx| {
                                let _ = this_pick.update(cx, |view, cx| {
                                    view.choose_project(Some(project_id), cx);
                                });
                            })
                            .selected(selected_project == Some(project_id)),
                        );
                    }
                }
                items
            },
        )
    }

    fn model_picker_has_no_providers(&self, cx: &App) -> bool {
        self.upgrade_workspace().is_some_and(|workspace| {
            let raku = workspace.read(cx);
            picker_has_no_providers(
                &raku.probes,
                &raku.state.disabled_providers,
                None,
                raku.provider_detection_completed,
            )
        })
    }

    fn sync_model_picker(&mut self, reset: bool, cx: &App) {
        let Some(workspace) = self.upgrade_workspace() else {
            return;
        };
        let raku = workspace.read(cx);
        let query = self.model_search.read(cx).content().trim();
        let rows = grouped_models(
            &raku.probes,
            &raku.state.favorite_models,
            &raku.state.disabled_providers,
            None,
            query,
        );
        let selected = raku
            .build_quick_entry_session(
                self.selected_project.unwrap_or(Uuid::nil()),
                self.selected_model.as_ref(),
            )
            .ok()
            .and_then(|session| {
                let id = raku.catalog_model_id_for_session(&session)?;
                rows.iter()
                    .position(|row| row.provider == session.provider && row.id.as_ref() == id)
            });
        self.model_picker.replace_with_max_height(
            rows,
            selected,
            !query.is_empty(),
            reset,
            QUICK_ENTRY_MODEL_PICKER_MAX_HEIGHT,
        );
    }

    fn choose_project(&mut self, project_id: Option<Uuid>, cx: &mut Context<Self>) {
        self.selected_project = project_id;
        if let Some(workspace) = self.upgrade_workspace() {
            workspace.update(cx, |raku, _| {
                raku.state.quick_entry_project = project_id;
                raku.save();
            });
        }
        self.follow_selection(cx);
    }

    fn choose_model(&mut self, provider: ProviderKind, model_id: String, cx: &mut Context<Self>) {
        self.selected_model = Some((provider, Some(model_id.clone())));
        if let Some(workspace) = self.upgrade_workspace() {
            workspace.update(cx, |raku, _| {
                raku.state.quick_entry_model = Some(FavoriteModel {
                    provider,
                    model: model_id,
                });
                raku.save();
            });
        }
        self.follow_selection(cx);
    }

    /// Complete from the project and provider just picked.
    fn follow_selection(&mut self, cx: &mut Context<Self>) {
        self.refresh_sources(false, cx);
        // A cached index lands without the notification a held send waits on.
        if self.held_send.is_some()
            && let Some(workspace) = self.upgrade_workspace()
        {
            workspace.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    /// Point the completion indexes at the picked project and provider.
    ///
    /// A cached index lands immediately; a miss starts a background scan that
    /// notifies the workspace, whose observer calls this again. `rescan` drops
    /// cached results first, while still drawing them until fresh ones land.
    fn refresh_sources(&mut self, rescan: bool, cx: &mut Context<Self>) {
        let Some(workspace) = self.upgrade_workspace() else {
            return;
        };
        let (commands_key, files_root) = workspace
            .read(cx)
            .quick_entry_source_keys(self.selected_project, self.selected_model.as_ref());
        self.set_source_keys(commands_key.clone(), files_root.clone(), cx);
        let rescan_commands = rescan && !self.sources.commands_loading;
        let rescan_files = rescan && !self.sources.files_loading;
        let (discovered, files) = workspace.update(cx, |raku, cx| {
            (
                commands_key
                    .as_ref()
                    .and_then(|key| raku.quick_entry_commands_for(key, rescan_commands, cx)),
                files_root
                    .as_ref()
                    .and_then(|root| raku.quick_entry_files_for(root, rescan_files, cx)),
            )
        });
        self.sources.commands_loading = commands_key.is_some() && discovered.is_none();
        self.sources.files_loading = files_root.is_some() && files.is_none();
        if let Some(files) = files {
            self.sources.files = files;
        }
        if let Some((key, discovered)) = commands_key.zip(discovered) {
            self.land_commands(key.0, discovered, cx);
        }
    }

    /// Drop what was drawn for another project or provider.
    fn set_source_keys(
        &mut self,
        commands_key: Option<SlashCommandKey>,
        files_root: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.sources.files_root != files_root {
            self.sources.files = Arc::default();
            self.sources.files_loading = false;
            self.sources.files_root = files_root;
        }
        if self.sources.commands_key != commands_key {
            self.sources.commands = Rc::default();
            self.sources.discovered = None;
            self.sources.commands_loading = false;
            self.sources.commands_key = commands_key;
            self.autocomplete.clear_results();
            self.sync_argument_hint(cx);
        }
    }

    fn land_commands(
        &mut self,
        provider: ProviderKind,
        discovered: Arc<Vec<SlashCommand>>,
        cx: &mut Context<Self>,
    ) {
        if self
            .sources
            .discovered
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &discovered))
        {
            return;
        }
        self.sources.commands = Rc::new(new_task_commands(provider, &discovered));
        self.sources.discovered = Some(discovered);
        // A command typed before its index landed gets its hint now.
        self.sync_argument_hint(cx);
    }

    /// Show a command's argument hint after `/command `, as the composer does.
    fn sync_argument_hint(&self, cx: &mut Context<Self>) {
        let prompt = self.input.read(cx).content();
        let hint =
            composer_complete::inline_argument_hint(prompt, &self.sources.commands).map(|hint| {
                (
                    SharedString::from(prompt.to_owned()),
                    SharedString::from(hint.to_owned()),
                )
            });
        self.input
            .update(cx, |input, cx| input.set_trailing_hint(hint, cx));
    }

    /// The agents `@` offers: those a task on the picked provider may use.
    fn agents(&self, cx: &App) -> Vec<crate::model::SubagentToolAgent> {
        self.upgrade_workspace()
            .zip(self.sources.commands_key.as_ref())
            .map(|(workspace, key)| workspace.read(cx).subagent_tool_agents(key.0))
            .unwrap_or_default()
    }

    /// The prompt as it is sent, with the tokens picked into it.
    fn trimmed_prompt<'a>(&self, cx: &'a App) -> (&'a str, Vec<PromptToken>) {
        let input = self.input.read(cx);
        let content = input.content();
        let prompt = content.trim();
        let leading = content.len() - content.trim_start().len();
        let tokens = PromptToken::rebased(input.atoms(), prompt, -(leading as isize));
        (prompt, tokens)
    }

    /// The trimmed prompt and its tokens, typed references included.
    fn prompt_and_tokens(&self, cx: &App) -> (String, Vec<PromptToken>) {
        let (prompt, tokens) = self.trimmed_prompt(cx);
        let tokens = composer_complete::reference_tokens(
            prompt,
            &tokens,
            &self.sources.commands,
            &self.sources.files,
            &self.agents(cx),
        );
        (prompt.to_owned(), tokens)
    }

    /// Whether there is something to start a task with. `/plan` alone is a
    /// mode switch still waiting for its prompt.
    fn has_sendable_prompt(&self, cx: &App) -> bool {
        let input = self.input.read(cx);
        let prompt = input.content().trim();
        let bare_plan = prompt == "/plan"
            && self
                .sources
                .commands_key
                .as_ref()
                .is_some_and(|key| key.0.capabilities().plan_mode)
            && !input
                .atoms()
                .iter()
                .any(|token| token.kind == PromptTokenKind::Skill);
        !prompt.is_empty() && !bare_plan
    }

    fn autocomplete_trigger(&self, window: &Window, cx: &App) -> Option<Trigger> {
        let input = self.input.read(cx);
        let trigger = input
            .focus()
            .is_focused(window)
            .then(|| open_trigger(input.content(), input.cursor(), input.atoms()))
            .flatten();
        self.autocomplete.reconcile(trigger)
    }

    fn autocomplete_rows(&self, trigger: &Trigger, cx: &App) -> Rc<Vec<AutocompleteRow>> {
        self.autocomplete.rows(
            trigger,
            &AutocompleteSources {
                commands: &self.sources.commands,
                files: &self.sources.files,
                // Open tabs belong to the task on screen, not a new one.
                has_browser: false,
                has_terminal: false,
                // A provider switch clears the rows itself.
                agents_key: (true, None),
                agents: &|| self.agents(cx),
            },
        )
    }

    fn move_autocomplete(&mut self, key: &str, window: &Window, cx: &mut Context<Self>) {
        if let Some(trigger) = self.autocomplete_trigger(window, cx)
            && self
                .autocomplete
                .move_highlight(&self.autocomplete_rows(&trigger, cx), key)
        {
            cx.notify();
        }
    }

    /// Insert a row over the trigger: the clicked one, or the highlighted one.
    fn accept_autocomplete(
        &mut self,
        index: Option<usize>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self.autocomplete_trigger(window, cx) else {
            return;
        };
        let rows = self.autocomplete_rows(&trigger, cx);
        let index = index.unwrap_or_else(|| self.autocomplete.highlighted(&rows));
        let Some((insert, token)) = rows.get(index).and_then(|row| row.completion(trigger.kind))
        else {
            return;
        };
        self.input.update(cx, |input, cx| {
            input.insert_atom(trigger.range, &insert, token, cx);
        });
        cx.notify();
    }

    fn dismiss_autocomplete(&mut self, cx: &mut Context<Self>) {
        self.autocomplete.dismiss();
        cx.notify();
    }

    /// Whether more rows for `kind` may still arrive.
    fn autocomplete_loading(&self, kind: TriggerKind) -> bool {
        match kind {
            TriggerKind::Command => self.sources.commands_loading,
            // `@` offers skills as well as files.
            TriggerKind::File => self.sources.files_loading || self.sources.commands_loading,
        }
    }

    /// The line the popup must leave readable: the caret's, since a trigger
    /// that wrapped starts at an offset GPUI places on the line before.
    fn autocomplete_line(&self, trigger: &Trigger, cx: &App) -> Option<(Pixels, Pixels)> {
        self.input.read(cx).row_extent(trigger.range.end)
    }

    /// The popup and whether it has rows to pick, or `None` when idle. Reads
    /// only the prefetched indexes.
    fn render_autocomplete(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyElement, bool)> {
        let trigger = self.autocomplete_trigger(window, cx)?;
        let rows = self.autocomplete_rows(&trigger, cx);
        if rows.is_empty() && !self.autocomplete_loading(trigger.kind) {
            return None;
        }
        let input_focus = self.input.read(cx).focus();
        let viewport = window.viewport_size();
        let line = self.autocomplete_line(&trigger, cx)?;
        let placement = autocomplete_placement(line, viewport.height);
        // The line comes from the last painted frame, so an edit that wraps or
        // scrolls the text moves it one frame later. Look again until it rests.
        let placed = Some((trigger.clone(), line));
        if *self.placed.borrow() != placed {
            *self.placed.borrow_mut() = placed;
            let weak = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = weak.update(cx, |_, cx| cx.notify());
            });
        }
        let theme = Theme::current(cx);
        let weak = cx.entity().downgrade();
        let list = self.autocomplete.render_list(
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
        let popup = autocomplete_popup(
            list,
            input_focus,
            &theme,
            cx.listener(|this, _, _, cx| this.dismiss_autocomplete(cx)),
        )
        .w(viewport.width - px(2.0 * AUTOCOMPLETE_MARGIN))
        .max_h(placement.max_height);
        Some((
            deferred(
                anchored()
                    .position(point(px(AUTOCOMPLETE_MARGIN), placement.y))
                    .anchor(placement.anchor)
                    .snap_to_window_with_margin(px(AUTOCOMPLETE_MARGIN))
                    .child(popup),
            )
            .with_priority(1)
            .into_any_element(),
            !rows.is_empty(),
        ))
    }

    fn render_model_selector(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let no_providers = self.model_picker_has_no_providers(cx);
        let (provider, label) = self
            .upgrade_workspace()
            .map(|workspace| {
                workspace
                    .read(cx)
                    .quick_entry_model_trigger(self.selected_project, self.selected_model.as_ref())
            })
            .unwrap_or_else(|| (ProviderKind::default(), tr!("quick_entry.default_model")));

        let chip = if no_providers {
            MenuChip::new("quick-entry-model")
                .outlined()
                .icon("icons/alert.svg", theme.warning)
                .label(tr!("models.no_providers"))
        } else {
            MenuChip::new("quick-entry-model")
                .outlined()
                .provider(provider, provider_color(&theme, provider).opacity(0.9))
                .label(label)
        };

        let weak = cx.entity().downgrade();
        popover(
            chip.selected(self.model_menu.is_open()),
            &self.model_menu,
            MenuAlign::AboveLeft,
            move |popover, _, cx| {
                weak.read_with(cx, |this, cx| {
                    this.render_model_picker_panel(popover, &weak, cx)
                })
                .unwrap_or_else(|_| div().into_any_element())
            },
        )
    }

    fn render_model_picker_panel(
        &self,
        popover: &ContextMenuHandle,
        weak: &WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let no_providers = self.model_picker_has_no_providers(cx);
        let empty_label = if !self.model_search.read(cx).content().trim().is_empty() {
            tr!("models.none_found")
        } else if self.upgrade_workspace().is_some_and(|workspace| {
            let raku = workspace.read(cx);
            !raku.provider_model_discoveries_pending.is_empty()
                || !raku.provider_detection_completed
        }) {
            tr!("models.loading")
        } else {
            tr!("models.none_reported")
        };

        let nav_owner = weak.clone();
        let choose_owner = weak.clone();
        let confirm_owner = weak.clone();
        let fav_workspace = self.workspace.clone();
        let fav_cursor_owner = weak.clone();
        let fav_cursor_workspace = self.workspace.clone();

        let actions = ModelPickerActions {
            navigate: Rc::new(move |direction, by_group, cx| {
                let _ = nav_owner.update(cx, |this, cx| {
                    this.model_picker.navigate(direction, by_group);
                    cx.notify();
                });
            }),
            choose: Rc::new(move |provider, model_id, _, cx| {
                let _ = choose_owner.update(cx, |this, cx| {
                    this.choose_model(provider, model_id, cx);
                });
            }),
            toggle_favorite: Rc::new(move |provider, model_id, cx| {
                if let Some(workspace) = fav_workspace.as_ref().and_then(WeakEntity::upgrade) {
                    workspace.update(cx, |raku, cx| {
                        raku.toggle_favorite_model(provider, model_id, cx);
                    });
                }
            }),
            confirm: Rc::new(move |_, cx| {
                let _ = confirm_owner.update(cx, |this, cx| {
                    if let Some((provider, model_id)) = this.model_picker.cursor_row() {
                        this.choose_model(provider, model_id, cx);
                    }
                });
            }),
            toggle_favorite_cursor: Rc::new(move |cx| {
                let target = fav_cursor_owner
                    .read_with(cx, |this, _| this.model_picker.cursor_row())
                    .ok()
                    .flatten();
                if let Some((provider, model_id)) = target
                    && let Some(workspace) =
                        fav_cursor_workspace.as_ref().and_then(WeakEntity::upgrade)
                {
                    workspace.update(cx, |raku, cx| {
                        raku.toggle_favorite_model(provider, model_id, cx);
                    });
                }
            }),
        };

        render_model_picker_panel(
            &self.model_picker,
            self.model_search.clone(),
            &self.model_picker_empty_focus,
            no_providers,
            empty_label,
            popover,
            self.workspace.clone(),
            actions,
            cx,
        )
    }

    #[cfg(test)]
    fn new_for_test(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line()
                .submit_on_enter()
                .tab_index(0)
        });
        let model_search = cx.new(|cx| {
            TextInput::new(window, cx)
                .clear_on_escape()
                .keep_focus_on_outside_click()
                .placeholder(tr!("input.search_models"))
        });
        let input_focus = input.read(cx).focus();
        cx.subscribe_in(&input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Edited) {
                if this.error_message.is_some() {
                    this.error_message = None;
                }
                cx.notify();
            }
        })
        .detach();
        let project_menu = ContextMenuHandle::new(cx).on_toggle({
            let input_focus = input_focus.clone();
            move |open, window, cx| {
                if !open {
                    window.focus(&input_focus, cx);
                }
            }
        });
        let model_menu = ContextMenuHandle::new(cx).on_toggle({
            let input_focus = input_focus.clone();
            move |open, window, cx| {
                if !open {
                    window.focus(&input_focus, cx);
                }
            }
        });
        let this = Self {
            workspace: None,
            input,
            selected_project: None,
            selected_model: None,
            project_menu,
            model_menu,
            model_picker: ModelPicker::default(),
            model_search,
            model_picker_empty_focus: cx.focus_handle(),
            autocomplete: AutocompleteUi::new(),
            sources: QuickEntrySources::default(),
            root_focus: cx.focus_handle(),
            send_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            visible: true,
            submitting: false,
            held_send: None,
            placed: RefCell::new(None),
            error_message: None,
        };
        this.focus_input(window, cx);
        this
    }
}

impl Render for QuickEntryWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let (autocomplete, autocomplete_actionable) = self
            .render_autocomplete(window, cx)
            .map_or((None, false), |(popup, actionable)| {
                (Some(popup), actionable)
            });
        let autocomplete_loading = autocomplete.is_some() && !autocomplete_actionable;
        let interface_font = self
            .upgrade_workspace()
            .map(|workspace| workspace.read(cx).fonts.interface_font());
        let can_send = self.has_sendable_prompt(cx) && !self.submitting;
        let input_focus = self.input.read(cx).focus();
        let project_selector = self.render_project_selector(cx);
        let model_selector = self.render_model_selector(cx);
        let error_message = self.error_message.clone();

        let action_button = if self.submitting {
            composer_preparing_action("quick-entry-send", &theme).into_any_element()
        } else {
            composer_send_action("quick-entry-send", can_send, &theme)
                .track_focus(&self.send_focus)
                .tab_index(0)
                .tab_stop(can_send)
                .focus_visible(|style| style.border_1().border_color(theme.focus_ring()))
                .tooltip(Tooltip::text(tr!("quick_entry.send")))
                .on_activation(cx, |this, window, cx| {
                    this.submit(false, window, cx);
                })
                .into_any_element()
        };

        div()
            .id("quick-entry-root")
            .key_context("QuickEntry")
            .track_focus(&self.root_focus)
            .tab_group()
            .tab_stop(false)
            .when_some(interface_font, |root, font| root.font(font))
            .size_full()
            .rounded(px(QUICK_ENTRY_RADIUS))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.composer)
            .flex()
            .flex_col()
            .on_action(cx.listener(Self::dismiss_action))
            .on_action(|_: &QuickEntryFocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &QuickEntryFocusPrev, window, cx| window.focus_prev(cx))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                this.dismiss(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleModelPicker, window, cx| {
                if this.project_menu.is_open() {
                    this.project_menu.close(window, cx);
                }
                crate::ui::menu::toggle_popover(&this.model_menu, MenuAlign::AboveLeft, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SubmitSteer, window, cx| {
                this.submit(true, window, cx);
            }))
            // Top drag strip so dragging the card chrome moves the panel
            // without interfering with text selection inside the input.
            .child(
                div()
                    .w_full()
                    .h(px(14.0))
                    .flex_none()
                    .rounded_t(px(QUICK_ENTRY_INNER_RADIUS))
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        crate::platform::start_window_move(window);
                    }),
            )
            // Prompt input area
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pb(px(6.0))
                    .flex()
                    .flex_col()
                    // As in the composer card: the context routes the popup's
                    // keys here only while it is open.
                    .when(autocomplete_actionable, |area| {
                        area.key_context("ComposerAutocomplete")
                            .on_action(cx.listener(|this, _: &SelectNextEntry, window, cx| {
                                this.move_autocomplete("down", window, cx);
                            }))
                            .on_action(cx.listener(|this, _: &SelectPreviousEntry, window, cx| {
                                this.move_autocomplete("up", window, cx);
                            }))
                            .on_action(cx.listener(|this, _: &ConfirmEntry, window, cx| {
                                this.accept_autocomplete(None, window, cx);
                            }))
                    })
                    .when(autocomplete_loading, |area| {
                        area.key_context("ComposerAutocompleteLoading")
                    })
                    .when(autocomplete.is_some(), |area| {
                        area.on_action(cx.listener(|this, _: &DismissMenu, _, cx| {
                            this.dismiss_autocomplete(cx);
                        }))
                    })
                    .children(autocomplete)
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        if !window.default_prevented() {
                            window.focus(&input_focus, cx);
                        }
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .text_size(sp(14.5))
                            .line_height(sp(21.0))
                            .text_color(theme.text)
                            .child(self.input.clone()),
                    )
                    .when_some(error_message, |container, message| {
                        container.child(
                            div()
                                .px(px(16.0))
                                .pt(px(4.0))
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .text_color(theme.danger)
                                .child(message),
                        )
                    }),
            )
            // Compact footer bar (empty space drags the panel)
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded_b(px(QUICK_ENTRY_INNER_RADIUS))
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        if !window.default_prevented() {
                            crate::platform::start_window_move(window);
                        }
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(project_selector)
                            .child(model_selector),
                    )
                    .child(action_button),
            )
    }
}

/// Fallback initial frame used before AppKit positions the panel on the
/// cursor's display.
fn quick_entry_initial_bounds(cx: &App) -> (WindowBounds, Option<gpui::DisplayId>) {
    let display = cx.primary_display();
    let display_id = display.as_ref().map(|d| d.id());
    let bounds = if let Some(display) = display {
        let visible = display.visible_bounds();
        let x = f32::from(visible.origin.x)
            + ((f32::from(visible.size.width) - QUICK_ENTRY_WIDTH) * 0.5).max(0.0);
        let y = f32::from(visible.origin.y)
            + (f32::from(visible.size.height) * QUICK_ENTRY_TOP_RATIO)
                .min((f32::from(visible.size.height) - QUICK_ENTRY_HEIGHT).max(0.0));
        Bounds::new(
            point(px(x), px(y)),
            size(px(QUICK_ENTRY_WIDTH), px(QUICK_ENTRY_HEIGHT)),
        )
    } else {
        Bounds::centered(
            None,
            size(px(QUICK_ENTRY_WIDTH), px(QUICK_ENTRY_HEIGHT)),
            cx,
        )
    };
    (WindowBounds::Windowed(bounds), display_id)
}

struct AutocompletePlacement {
    anchor: Anchor,
    y: Pixels,
    max_height: Pixels,
}

/// Put the popup on the roomier side of the line being typed. The panel is
/// short and nothing draws outside it, so the popup covers the footer below
/// the first lines and the text above the last ones.
fn autocomplete_placement(
    (line_top, line_bottom): (Pixels, Pixels),
    viewport_height: Pixels,
) -> AutocompletePlacement {
    let inset = px(AUTOCOMPLETE_GAP + AUTOCOMPLETE_MARGIN);
    let below = viewport_height - line_bottom - inset;
    let above = line_top - inset;
    let (anchor, y, room) = if below >= above {
        (Anchor::TopLeft, line_bottom + px(AUTOCOMPLETE_GAP), below)
    } else {
        (Anchor::BottomLeft, line_top - px(AUTOCOMPLETE_GAP), above)
    };
    AutocompletePlacement {
        anchor,
        y,
        max_height: room.clamp(Pixels::ZERO, px(AUTOCOMPLETE_MAX_HEIGHT)),
    }
}

/// The discovered commands that can start a task. The rest act on one that
/// already exists: its history, its goal, its service tier.
fn new_task_commands(provider: ProviderKind, commands: &[SlashCommand]) -> Vec<SlashCommand> {
    commands
        .iter()
        .filter(|command| match command.scope {
            CommandScope::Raku => command.name == "plan",
            CommandScope::Builtin if command.template.is_none() => match command.name.as_str() {
                "compact" => false,
                "fast" => provider != ProviderKind::Codex,
                "goal" => !provider.capabilities().goals,
                _ => true,
            },
            _ => true,
        })
        .cloned()
        .collect()
}

/// Take `/plan <prompt>` apart: whether the task starts in plan mode, and the
/// prompt its provider receives. A skill named `plan` keeps precedence.
fn split_plan_prompt(
    provider: ProviderKind,
    prompt: String,
    tokens: Vec<PromptToken>,
) -> (bool, String, Vec<PromptToken>) {
    let is_skill = tokens
        .iter()
        .any(|token| token.start == 0 && token.kind == PromptTokenKind::Skill);
    match composer_complete::plan_mode_prompt_start(&prompt) {
        Some(start) if provider.capabilities().plan_mode && !is_skill => {
            let rest = prompt[start..].to_owned();
            let tokens = PromptToken::rebased(&tokens, &rest, -(start as isize));
            (true, rest, tokens)
        }
        _ => (false, prompt, tokens),
    }
}

/// Whether Quick Entry can offer this project.
fn project_selectable(state: &PersistedState, project_id: Uuid) -> bool {
    !state.removed_project_ids.contains(&project_id)
        && state
            .projects
            .iter()
            .any(|project| project.id == project_id && !project.is_projectless())
}

/// The project and model last picked in Quick Entry, minus a project that has
/// since been removed.
fn remembered_quick_entry_choices(
    state: &PersistedState,
) -> (Option<Uuid>, Option<(ProviderKind, Option<String>)>) {
    (
        state
            .quick_entry_project
            .filter(|id| project_selectable(state, *id)),
        state
            .quick_entry_model
            .as_ref()
            .map(|choice| (choice.provider, Some(choice.model.clone()))),
    )
}

/// Build the `AgentSession` Quick Entry would create for `project_id`,
/// respecting the project's worktree preference, remembered project model
/// selection, optional explicit model override, and enabled provider set.
///
/// The override may be a choice remembered from an earlier launch, so one
/// whose provider is no longer enabled is ignored rather than an error.
pub(super) fn build_quick_entry_session_from_state(
    state: &PersistedState,
    project_id: Uuid,
    model_override: Option<&(ProviderKind, Option<String>)>,
    provider_enabled: impl Fn(ProviderKind) -> bool,
) -> Result<AgentSession, String> {
    let mut session = state.new_session(project_id);
    session.workspace = state.new_task_workspace(project_id);
    match model_override.filter(|(provider, _)| provider_enabled(*provider)) {
        Some((provider, model)) => {
            if *provider != session.provider {
                session.provider = *provider;
                session.agent_preset = None;
                session.model = None;
                session.reasoning_effort = None;
                session.service_tier = None;
                session.context_window = None;
            }
            if let Some(model_id) = model
                && session.model.as_ref() != Some(model_id)
            {
                (
                    session.reasoning_effort,
                    session.service_tier,
                    session.context_window,
                ) = state.model_traits_for(session.provider, model_id);
                session.model = Some(model_id.clone());
            }
        }
        None => {
            let provider = if provider_enabled(session.provider) {
                session.provider
            } else {
                ProviderKind::ALL
                    .into_iter()
                    .find(|provider| provider_enabled(*provider))
                    .ok_or_else(|| tr!("quick_entry.no_provider"))?
            };
            if provider != session.provider {
                session.provider = provider;
                session.agent_preset = None;
                session.model = None;
                session.reasoning_effort = None;
                session.service_tier = None;
                session.context_window = None;
            }
        }
    }
    Ok(session)
}

impl Raku {
    pub(crate) fn quick_entry_hotkey(&self) -> Option<(u32, u32)> {
        self.state.quick_entry_shortcut.carbon_hotkey()
    }

    /// Bind the saved shortcut at launch, before the menus are first built.
    pub(crate) fn bind_initial_quick_entry_shortcut(&self, cx: &mut App) {
        bind_quick_entry_shortcut(None, self.state.quick_entry_shortcut, cx);
    }

    /// Swap the shortcut shown on the Quick Entry menu item.
    pub(super) fn rebind_quick_entry_shortcut(&self, previous: QuickEntryShortcut, cx: &mut App) {
        bind_quick_entry_shortcut(Some(previous), self.state.quick_entry_shortcut, cx);
        refresh_app_menus(cx);
    }

    /// Toggle (or lazily open) the floating Quick Entry window.
    pub(crate) fn toggle_quick_entry(&mut self, cx: &mut Context<Self>) {
        let workspace = cx.entity();
        cx.defer(move |cx| {
            if let Some(existing) = cx
                .windows()
                .into_iter()
                .find_map(|handle| handle.downcast::<QuickEntryWindow>())
            {
                let _ = existing.update(cx, |view, window, cx| view.toggle(window, cx));
                return;
            }
            let (window_bounds, display_id) = quick_entry_initial_bounds(cx);
            let options = WindowOptions {
                kind: WindowKind::PopUp,
                titlebar: None,
                window_bounds: Some(window_bounds),
                is_movable: true,
                is_resizable: false,
                app_owns_titlebar_drag: true,
                window_background: WindowBackgroundAppearance::Transparent,
                display_id,
                focus: true,
                show: true,
                ..Default::default()
            };
            if let Err(error) = cx.open_window(options, |window, cx| {
                cx.new(|cx| QuickEntryWindow::new(workspace.clone(), window, cx))
            }) {
                workspace.update(cx, |raku, cx| {
                    raku.show_toast(error.to_string());
                    cx.notify();
                });
            }
        });
    }

    pub(super) fn toggle_quick_entry_action(
        &mut self,
        _: &ToggleQuickEntry,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_quick_entry(cx);
    }

    fn build_quick_entry_session(
        &self,
        project_id: Uuid,
        model_override: Option<&(ProviderKind, Option<String>)>,
    ) -> Result<AgentSession, String> {
        build_quick_entry_session_from_state(&self.state, project_id, model_override, |provider| {
            self.provider_enabled(provider)
        })
    }

    fn quick_entry_model_trigger(
        &self,
        project_id: Option<Uuid>,
        model_override: Option<&(ProviderKind, Option<String>)>,
    ) -> (ProviderKind, String) {
        // `Uuid::nil()` matches `PersistedState::model_selection_key(None)`, so
        // previewing and dispatching resolve the exact same provider and model.
        let Ok(session) =
            self.build_quick_entry_session(project_id.unwrap_or(Uuid::nil()), model_override)
        else {
            return (ProviderKind::default(), tr!("quick_entry.default_model"));
        };
        let model_id = self.catalog_model_id_for_session(&session);
        let label = self.model_display_name(session.provider, model_id);
        (session.provider, label)
    }

    fn dispatch_quick_entry(
        &mut self,
        submission: QuickEntrySubmission,
        quick_entry_window: Option<WindowHandle<QuickEntryWindow>>,
        cx: &mut Context<Self>,
    ) -> Result<QuickEntryDispatch, String> {
        // Validate against the same session builder that will create the task.
        let preview_project_id = submission.project_id.unwrap_or(Uuid::nil());
        let _ = self.build_quick_entry_session(preview_project_id, submission.model.as_ref())?;

        if let Some(project_id) = submission.project_id {
            self.start_quick_entry_task(project_id, submission, cx)?;
            return Ok(QuickEntryDispatch::Completed);
        }

        // Projectless task: create the workspace directory off the UI thread
        // and only clear/hide Quick Entry once the daemon succeeds.
        let workspace_client = raku_client::WorkspaceClient::new(self.daemon.client());
        let prompt_for_slug = submission.prompt.clone();
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace_client.request(
                        raku_client::WorkspaceOperation::CreateProjectlessWorkspace {
                            prompt: Some(prompt_for_slug),
                        },
                    )? {
                        raku_client::WorkspaceResult::ProjectlessWorkspace { cwd } => Ok(cwd),
                        _ => anyhow::bail!("the daemon returned an invalid projectless response"),
                    }
                })
                .await;
            let outcome: Result<(), String> = raku
                .update(cx, |raku, cx| match result {
                    Ok(cwd) => {
                        let mut project = Project::from_path(cwd);
                        project.name = Project::PROJECTLESS_NAME.to_owned();
                        let project_id = project.id;
                        raku.state.projects.push(project);
                        raku.start_quick_entry_task(project_id, submission, cx)
                    }
                    Err(error) => Err(tr!("errors.create_projectless_task", error = error)),
                })
                .unwrap_or_else(|_| Err(tr!("quick_entry.no_provider")));

            if let Some(handle) = quick_entry_window {
                let _ = handle.update(cx, |view, window, cx| match outcome {
                    Ok(()) => view.finish_submit(window, cx),
                    Err(message) => view.fail_submit(message, window, cx),
                });
            } else if let Err(message) = outcome {
                let _ = raku.update(cx, |raku, cx| {
                    raku.show_toast(message);
                    cx.notify();
                });
            }
        })
        .detach();

        Ok(QuickEntryDispatch::Pending)
    }

    /// Create the task in `project_id` and send it the prompt.
    fn start_quick_entry_task(
        &mut self,
        project_id: Uuid,
        submission: QuickEntrySubmission,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut session = self.build_quick_entry_session(project_id, submission.model.as_ref())?;
        let session_id = session.id;
        let (plan_mode, prompt, tokens) =
            split_plan_prompt(session.provider, submission.prompt, submission.tokens);
        session.plan_mode |= plan_mode;
        self.state.push_session(session);
        self.quick_entry_commands
            .insert(session_id, submission.commands);
        self.submit_submission_for_session(
            session_id,
            ComposerSubmission {
                tokens,
                ..ComposerSubmission::plain(prompt)
            },
            cx,
        );
        if !self.submission_preparations.contains(&session_id) {
            self.quick_entry_commands.remove(&session_id);
        }
        if submission.open_main_window {
            self.reveal_quick_entry_session(session_id, cx);
        }
        cx.notify();
        Ok(())
    }

    /// What Quick Entry completes from: the command scan and the file list. A
    /// task without a project gets its folder on sending, so until then its
    /// commands are the user's own and there are no files to offer.
    fn quick_entry_source_keys(
        &self,
        project_id: Option<Uuid>,
        model_override: Option<&(ProviderKind, Option<String>)>,
    ) -> (Option<SlashCommandKey>, Option<PathBuf>) {
        let Ok(session) =
            self.build_quick_entry_session(project_id.unwrap_or(Uuid::nil()), model_override)
        else {
            return (None, None);
        };
        let project_root = project_id.and_then(|id| {
            self.state
                .projects
                .iter()
                .find(|project| project.id == id)
                .map(|project| project.path.clone())
        });
        let provider = session.provider;
        let binary_override = self.state.provider_binary_overrides.get(&provider).cloned();
        let commands_key = project_root
            .clone()
            .or_else(crate::projectless::workspace_root)
            .map(|root| (provider, root, binary_override));
        (commands_key, project_root)
    }

    fn quick_entry_commands_for(
        &mut self,
        key: &SlashCommandKey,
        rescan: bool,
        cx: &mut Context<Self>,
    ) -> Option<Arc<Vec<SlashCommand>>> {
        if rescan {
            self.slash_commands.invalidate(key);
        }
        match self.slash_commands.read(key) {
            Query::Ready(commands) => Some(commands),
            Query::Pending => None,
            Query::Missing(token) => {
                self.fetch_slash_commands(key.clone(), token, cx);
                None
            }
        }
    }

    fn quick_entry_files_for(
        &mut self,
        root: &PathBuf,
        rescan: bool,
        cx: &mut Context<Self>,
    ) -> Option<Arc<Vec<FileEntry>>> {
        if rescan {
            self.mention_files.invalidate(root);
        }
        match self.mention_files.read(root) {
            Query::Ready(files) => Some(files.entries.clone()),
            Query::Pending => None,
            Query::Missing(token) => {
                self.fetch_project_files(root.clone(), token, cx);
                None
            }
        }
    }

    fn reveal_quick_entry_session(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        self.select_session(session_id, cx);
        let _ = self.window_handle.update(cx, |_, window, cx| {
            window.activate_window();
            cx.activate(true);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn menu_shortcut_follows_the_quick_entry_setting(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let bound = |cx: &App| -> Vec<gpui::Keystroke> {
                cx.key_bindings()
                    .borrow()
                    .bindings_for_action(&crate::ToggleQuickEntry)
                    .map(|binding| binding.keystrokes()[0].inner().clone())
                    .collect()
            };
            let mut previous = None;
            // Ends by returning to a shortcut that was unbound earlier.
            for shortcut in QuickEntryShortcut::ALL
                .into_iter()
                .chain([QuickEntryShortcut::AltSpace])
            {
                bind_quick_entry_shortcut(previous, shortcut, cx);
                let expected: Vec<_> = shortcut
                    .keystroke()
                    .map(|keystroke| gpui::Keystroke::parse(keystroke).unwrap())
                    .into_iter()
                    .collect();
                assert_eq!(bound(cx), expected);
                previous = Some(shortcut);
            }
        });
    }

    #[test]
    fn quick_entry_shortcut_carbon_mappings_match_expected_modifiers() {
        assert_eq!(QuickEntryShortcut::default(), QuickEntryShortcut::AltSpace);
        assert_eq!(
            QuickEntryShortcut::AltSpace.carbon_hotkey(),
            Some((49, 0x0800))
        );
        assert_eq!(
            QuickEntryShortcut::ShiftAltSpace.carbon_hotkey(),
            Some((49, 0x0200 | 0x0800))
        );
        assert_eq!(
            QuickEntryShortcut::CtrlShiftSpace.carbon_hotkey(),
            Some((49, 0x1000 | 0x0200))
        );
        assert_eq!(
            QuickEntryShortcut::ShiftCmdSpace.carbon_hotkey(),
            Some((49, 0x0200 | 0x0100))
        );
        assert_eq!(
            QuickEntryShortcut::CtrlAltSpace.carbon_hotkey(),
            Some((49, 0x1000 | 0x0800))
        );
        assert_eq!(QuickEntryShortcut::Disabled.carbon_hotkey(), None);
    }

    #[test]
    fn quick_entry_session_respects_project_worktree_preference() {
        let mut state = PersistedState::empty();
        let project = Project::from_path(PathBuf::from("/tmp/quick-entry-worktree-test"));
        let project_id = project.id;
        state.projects.push(project);
        state.remember_workspace_choice(
            project_id,
            &SessionWorkspace::NewWorktree { base_branch: None },
        );

        let session =
            build_quick_entry_session_from_state(&state, project_id, None, |_| true).unwrap();
        assert_eq!(
            session.workspace,
            SessionWorkspace::NewWorktree { base_branch: None }
        );

        let projectless_session =
            build_quick_entry_session_from_state(&state, Uuid::nil(), None, |_| true).unwrap();
        assert_eq!(projectless_session.workspace, SessionWorkspace::Local);
    }

    #[test]
    fn quick_entry_session_prefers_project_remembered_model_over_last_model() {
        let mut state = PersistedState::empty();
        state.last_provider = ProviderKind::Claude;
        state.last_model = Some("claude-sonnet".into());

        let project = Project::from_path(PathBuf::from("/tmp/quick-entry-model-test"));
        let project_id = project.id;
        state.projects.push(project);
        let mut remembered = AgentSession::new(project_id, ProviderKind::Codex);
        remembered.model = Some("gpt-5".into());
        let remembered_id = remembered.id;
        state.push_session(remembered);
        state.remember_session_model_selection(remembered_id);

        let session =
            build_quick_entry_session_from_state(&state, project_id, None, |_| true).unwrap();
        assert_eq!(session.provider, ProviderKind::Codex);
        assert_eq!(session.model.as_deref(), Some("gpt-5"));

        // Explicit override replaces the project's remembered provider/model.
        let override_model = (ProviderKind::Claude, Some("claude-opus".to_owned()));
        let overridden =
            build_quick_entry_session_from_state(&state, project_id, Some(&override_model), |_| {
                true
            })
            .unwrap();
        assert_eq!(overridden.provider, ProviderKind::Claude);
        assert_eq!(overridden.model.as_deref(), Some("claude-opus"));
    }

    #[test]
    fn remembered_choices_skip_removed_projects_and_disabled_providers() {
        let mut state = PersistedState::empty();
        assert_eq!(remembered_quick_entry_choices(&state), (None, None));

        let project = Project::from_path(PathBuf::from("/tmp/quick-entry-remember-test"));
        let project_id = project.id;
        state.projects.push(project);
        state.quick_entry_project = Some(project_id);
        state.quick_entry_model = Some(FavoriteModel {
            provider: ProviderKind::Claude,
            model: "claude-opus".into(),
        });
        let model = Some((ProviderKind::Claude, Some("claude-opus".to_owned())));
        assert_eq!(
            remembered_quick_entry_choices(&state),
            (Some(project_id), model.clone())
        );

        state.removed_project_ids.insert(project_id);
        assert_eq!(
            remembered_quick_entry_choices(&state),
            (None, model.clone())
        );

        let session =
            build_quick_entry_session_from_state(&state, Uuid::nil(), model.as_ref(), |provider| {
                provider != ProviderKind::Claude
            })
            .unwrap();
        assert_eq!(session.provider, ProviderKind::Codex);
        assert_eq!(session.model, None);
    }

    fn command(name: &str, scope: CommandScope) -> SlashCommand {
        SlashCommand {
            name: name.into(),
            description: String::new(),
            scope,
            argument_hint: None,
            template: None,
        }
    }

    #[test]
    fn only_commands_that_can_start_a_task_are_offered() {
        let discovered = [
            command("resume", CommandScope::Raku),
            command("plan", CommandScope::Raku),
            command("compact", CommandScope::Builtin),
            command("fast", CommandScope::Builtin),
            command("goal", CommandScope::Builtin),
            command("review", CommandScope::Builtin),
            command("release", CommandScope::Project),
            command("compact", CommandScope::Skill),
        ];
        let offered = new_task_commands(ProviderKind::Codex, &discovered)
            .into_iter()
            .map(|command| (command.name, command.scope))
            .collect::<Vec<_>>();
        assert_eq!(
            offered,
            [
                ("plan".to_owned(), CommandScope::Raku),
                ("review".to_owned(), CommandScope::Builtin),
                ("release".to_owned(), CommandScope::Project),
                ("compact".to_owned(), CommandScope::Skill),
            ]
        );
    }

    #[test]
    fn plan_prefix_becomes_plan_mode_and_tokens_follow_the_prompt() {
        let provider = ProviderKind::ALL
            .into_iter()
            .find(|provider| provider.capabilities().plan_mode)
            .unwrap();
        let prompt = "/plan use @deploy";
        let token = |start: usize, end: usize, kind, name: &str| PromptToken {
            start,
            end,
            kind,
            name: name.into(),
        };
        let tokens = vec![
            token(0, 5, PromptTokenKind::Command, "plan"),
            token(10, 17, PromptTokenKind::Skill, "deploy"),
        ];
        assert_eq!(
            split_plan_prompt(provider, prompt.into(), tokens),
            (
                true,
                "use @deploy".to_owned(),
                vec![token(4, 11, PromptTokenKind::Skill, "deploy")]
            )
        );

        let skill = vec![token(0, 5, PromptTokenKind::Skill, "plan")];
        assert_eq!(
            split_plan_prompt(provider, "/plan it".into(), skill.clone()),
            (false, "/plan it".to_owned(), skill)
        );
    }

    #[test]
    fn autocomplete_stays_inside_the_panel_on_the_roomier_side() {
        let height = px(QUICK_ENTRY_HEIGHT);
        let first = autocomplete_placement((px(20.0), px(42.0)), height);
        assert_eq!(first.anchor, Anchor::TopLeft);
        assert_eq!(first.y + first.max_height, height - px(AUTOCOMPLETE_MARGIN));

        let last = autocomplete_placement((px(134.0), px(156.0)), height);
        assert_eq!(last.anchor, Anchor::BottomLeft);
        assert_eq!(last.y - last.max_height, px(AUTOCOMPLETE_MARGIN));
    }

    #[gpui::test]
    fn autocomplete_inserts_a_token_from_the_keyboard(cx: &mut TestAppContext) {
        init_test_app(cx);
        let (view, cx) = cx.add_window_view(QuickEntryWindow::new_for_test);
        cx.update(|_, cx| {
            view.update(cx, |this, _| {
                this.sources.commands = Rc::new(vec![
                    command("deploy", CommandScope::Skill),
                    command("design", CommandScope::Skill),
                ]);
            });
        });
        cx.run_until_parked();

        // The first press of each key belongs to the open popup.
        cx.simulate_input("/de");
        cx.run_until_parked();
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        cx.read(|cx| {
            let view = view.read(cx);
            assert_eq!(view.input.read(cx).content(), "/design ");
            let (prompt, tokens) = view.prompt_and_tokens(cx);
            assert_eq!(prompt, "/design");
            assert_eq!(tokens.len(), 1);
            assert_eq!(tokens[0].kind, PromptTokenKind::Skill);
            assert_eq!(tokens[0].name, "design");
        });

        // Escape closes the popup, not the panel.
        cx.simulate_input("@de");
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.read(|cx| {
            let view = view.read(cx);
            assert!(view.visible);
            assert_eq!(view.input.read(cx).content(), "/design @de");
        });
        assert!(
            cx.update(|window, cx| { view.read(cx).autocomplete_trigger(window, cx).is_none() })
        );
    }

    /// A provider with plan mode, so `/plan` is Raku's own switch.
    fn plan_provider() -> ProviderKind {
        ProviderKind::ALL
            .into_iter()
            .find(|provider| provider.capabilities().plan_mode)
            .unwrap()
    }

    fn scan_key(provider: ProviderKind) -> Option<SlashCommandKey> {
        Some((provider, PathBuf::from("/tmp/quick-entry"), None))
    }

    /// A Quick Entry window whose first command scan is still running.
    fn loading_window(
        cx: &mut TestAppContext,
    ) -> (Entity<QuickEntryWindow>, &mut gpui::VisualTestContext) {
        init_test_app(cx);
        let (view, cx) = cx.add_window_view(QuickEntryWindow::new_for_test);
        view.update(cx, |this, cx| {
            this.set_source_keys(scan_key(plan_provider()), None, cx);
            this.sources.commands_loading = true;
        });
        cx.run_until_parked();
        (view, cx)
    }

    fn land(
        this: &mut QuickEntryWindow,
        commands: Vec<SlashCommand>,
        cx: &mut Context<QuickEntryWindow>,
    ) {
        this.sources.commands_loading = false;
        this.land_commands(plan_provider(), Arc::new(commands), cx);
    }

    fn set_prompt(view: &Entity<QuickEntryWindow>, prompt: &str, cx: &mut gpui::VisualTestContext) {
        let input = cx.read_entity(view, |this, _| this.input.clone());
        input.update(cx, |input, cx| input.set_content(prompt.to_owned(), cx));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn bare_plan_waits_for_a_prompt_even_while_commands_load(cx: &mut TestAppContext) {
        let (view, cx) = loading_window(cx);
        for (prompt, sendable) in [("/plan", false), (" /plan ", false), ("/plan it", true)] {
            set_prompt(&view, prompt, cx);
            cx.read_entity(&view, |this, cx| {
                assert_eq!(this.has_sendable_prompt(cx), sendable, "{prompt:?}");
            });
        }

        // A skill of that name is a whole request on its own.
        let input = cx.read_entity(&view, |this, _| this.input.clone());
        input.update(cx, |input, cx| {
            let skill = PromptToken {
                start: 0,
                end: 5,
                kind: PromptTokenKind::Skill,
                name: "plan".into(),
            };
            input.set_content_with_atoms("/plan", vec![skill], cx);
        });
        cx.read_entity(&view, |this, cx| assert!(this.has_sendable_prompt(cx)));
    }

    #[gpui::test]
    fn mentions_report_loading_while_skills_are_scanned(cx: &mut TestAppContext) {
        let (view, cx) = loading_window(cx);
        cx.read_entity(&view, |this, _| {
            assert!(!this.sources.files_loading);
            assert!(this.autocomplete_loading(TriggerKind::File));
            assert!(this.autocomplete_loading(TriggerKind::Command));
        });
        view.update(cx, |this, cx| {
            land(this, Vec::new(), cx);
            assert!(!this.autocomplete_loading(TriggerKind::File));
        });
    }

    #[gpui::test]
    fn switching_provider_drops_the_old_argument_hint(cx: &mut TestAppContext) {
        let (view, cx) = loading_window(cx);
        let input = cx.read_entity(&view, |this, _| this.input.clone());
        set_prompt(&view, "/review ", cx);
        view.update(cx, |this, cx| {
            let mut review = command("review", CommandScope::Project);
            review.argument_hint = Some("[pr]".into());
            land(this, vec![review], cx);
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.trailing_hint(), Some("[pr]"));
        });

        let other = ProviderKind::ALL
            .into_iter()
            .find(|provider| *provider != plan_provider())
            .unwrap();
        view.update(cx, |this, cx| {
            this.set_source_keys(scan_key(other), None, cx)
        });
        cx.read_entity(&input, |input, _| assert_eq!(input.trailing_hint(), None));
    }

    #[gpui::test]
    fn an_early_send_waits_for_the_commands_it_names(cx: &mut TestAppContext) {
        let (view, cx) = loading_window(cx);
        for (prompt, waits) in [
            ("fix the build", false),
            ("/plan fix the build", false),
            ("/release now", true),
            ("ship it with @deploy", true),
        ] {
            set_prompt(&view, prompt, cx);
            cx.read_entity(&view, |this, cx| {
                assert_eq!(this.needs_pending_commands(cx), waits, "{prompt:?}");
            });
        }

        set_prompt(&view, "/release now", cx);
        cx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.submit(true, window, cx);
                assert!(this.submitting);
                // Unrelated workspace news must not let it go early.
                this.release_held_send(window, cx);
                assert_eq!(this.held_send, Some(true));

                let mut release = command("release", CommandScope::Project);
                release.template = Some("Release: $ARGUMENTS".into());
                land(this, vec![release], cx);
                let (_, tokens) = this.prompt_and_tokens(cx);
                assert_eq!(tokens[0].kind, PromptTokenKind::Command);
                this.release_held_send(window, cx);
                assert_eq!(this.held_send, None);
                assert!(!this.submitting);
            });
        });
    }

    #[gpui::test]
    fn escape_takes_back_a_held_send(cx: &mut TestAppContext) {
        let (view, cx) = loading_window(cx);
        set_prompt(&view, "/release now", cx);
        cx.update(|window, cx| {
            view.update(cx, |this, cx| this.submit(false, window, cx));
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.read_entity(&view, |this, cx| {
            assert_eq!(this.held_send, None);
            assert!(!this.submitting);
            assert!(this.visible);
            assert_eq!(this.input.read(cx).content(), "/release now");
        });
    }

    #[gpui::test]
    fn the_popup_follows_a_mention_onto_its_wrapped_line(cx: &mut TestAppContext) {
        let (view, cx) = loading_window(cx);
        let line = |cx: &mut gpui::VisualTestContext| {
            cx.read_entity(&view, |this, cx| {
                let input = this.input.read(cx);
                input.row_extent(input.content().len()).unwrap()
            })
        };
        set_prompt(&view, "word", cx);
        let first = line(cx);
        let mut text = String::new();
        loop {
            set_prompt(&view, &format!("{text}word"), cx);
            if line(cx) != first {
                break;
            }
            text.push_str("word ");
            assert!(text.len() < 4000, "the prompt never wrapped");
        }

        let prompt = format!("{text}@deployment");
        set_prompt(&view, &prompt, cx);
        let caret = line(cx);
        assert!(caret.0 > first.0);
        cx.read_entity(&view, |this, cx| {
            let trigger = open_trigger(&prompt, prompt.len(), &[]).unwrap();
            assert_eq!(this.autocomplete_line(&trigger, cx), Some(caret));
        });
    }

    #[gpui::test]
    fn tab_and_click_pick_a_row_and_keep_the_prompt_focused(cx: &mut TestAppContext) {
        let (view, cx) = loading_window(cx);
        view.update(cx, |this, cx| {
            land(this, vec![command("deploy", CommandScope::Skill)], cx);
        });
        let input = cx.read_entity(&view, |this, _| this.input.clone());
        let focus = cx.read_entity(&input, |input, _| input.focus());
        let picked = |cx: &mut gpui::VisualTestContext| {
            cx.read_entity(&input, |input, _| {
                (input.content() == "/deploy ").then(|| input.atoms().len())
            })
        };

        cx.simulate_input("/de");
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(picked(cx), Some(1));
        assert!(cx.update(|window, _| focus.is_focused(window)));

        input.update(cx, |input, cx| input.clear(cx));
        cx.run_until_parked();
        cx.simulate_input("/de");
        cx.run_until_parked();
        // Step down past the group header, which ignores clicks.
        let (_, bottom) = cx.read_entity(&input, |input, _| input.row_extent(3).unwrap());
        for step in 1..=8 {
            let y = bottom + px(AUTOCOMPLETE_GAP + 8.0 * step as f32);
            cx.simulate_click(point(px(60.0), y), gpui::Modifiers::none());
            cx.run_until_parked();
            if picked(cx).is_some() {
                break;
            }
        }
        assert_eq!(picked(cx), Some(1));
        assert!(cx.update(|window, _| focus.is_focused(window)));
    }

    fn init_test_app(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::input::init(cx);
            crate::ui::menu::init(cx);
            crate::app::init_composer_autocomplete(cx);
            init_quick_entry_keys(cx);
        });
    }

    #[gpui::test]
    fn dropdown_close_restores_focus_to_quick_entry_input(cx: &mut TestAppContext) {
        init_test_app(cx);

        let (view, cx) = cx.add_window_view(QuickEntryWindow::new_for_test);
        cx.run_until_parked();

        let (input_focus, project_menu, model_menu) = cx.update(|_, cx| {
            let view = view.read(cx);
            (
                view.input.read(cx).focus(),
                view.project_menu.clone(),
                view.model_menu.clone(),
            )
        });

        for menu in [&project_menu, &model_menu] {
            cx.update(|window, cx| window.focus(menu.trigger_focus_handle(), cx));
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert!(menu.is_open());

            // Escape is handled by the menu itself; `on_toggle` must return
            // keyboard focus to the prompt input when the menu closes.
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert!(!menu.is_open());
            assert!(
                cx.update(|window, _| input_focus.is_focused(window)),
                "closing a Quick Entry dropdown must return keyboard focus to the prompt input"
            );
        }
    }

    #[gpui::test]
    fn fail_submit_preserves_prompt_and_surfaces_error(cx: &mut TestAppContext) {
        init_test_app(cx);

        let (view, cx) = cx.add_window_view(QuickEntryWindow::new_for_test);
        cx.run_until_parked();

        cx.update(|_, cx| {
            view.update(cx, |this, cx| {
                this.input.update(cx, |input, cx| {
                    input.set_content("draft prompt that must survive error", cx);
                });
            });
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.submitting = true;
                this.visible = false;
                this.fail_submit("daemon unavailable".into(), window, cx);
            });
        });
        cx.run_until_parked();

        cx.read(|cx| {
            let view = view.read(cx);
            assert!(!view.submitting);
            assert!(view.visible);
            assert_eq!(view.error_message.as_deref(), Some("daemon unavailable"));
            assert_eq!(
                view.input.read(cx).content(),
                "draft prompt that must survive error"
            );
        });
        assert!(
            cx.update(|window, cx| view.read(cx).input.read(cx).focus().is_focused(window)),
            "failed submit must return focus to the input so the user can edit or retry"
        );
    }

    #[gpui::test]
    fn tab_navigation_reaches_quick_entry_controls(cx: &mut TestAppContext) {
        init_test_app(cx);

        let (view, cx) = cx.add_window_view(QuickEntryWindow::new_for_test);
        cx.update(|_, cx| {
            view.update(cx, |this, cx| {
                this.input
                    .update(cx, |input, cx| input.set_content("hello", cx));
            });
        });
        cx.run_until_parked();

        let (input_focus, project_focus, model_focus, send_focus) = cx.update(|_, cx| {
            let view = view.read(cx);
            (
                view.input.read(cx).focus(),
                view.project_menu.trigger_focus_handle().clone(),
                view.model_menu.trigger_focus_handle().clone(),
                view.send_focus.clone(),
            )
        });
        assert!(
            cx.update(|window, _| input_focus.is_focused(window)),
            "input should start focused"
        );

        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| project_focus.is_focused(window)));

        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| model_focus.is_focused(window)));

        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| send_focus.is_focused(window)));

        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| input_focus.is_focused(window)));

        cx.simulate_keystrokes("shift-tab");
        assert!(cx.update(|window, _| send_focus.is_focused(window)));

        cx.simulate_keystrokes("shift-tab");
        assert!(cx.update(|window, _| model_focus.is_focused(window)));
    }
}
