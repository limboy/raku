use super::composer::next_picker_highlight;
use super::*;
use crate::theme::{DEFAULT_CODE_FAMILY, is_code_font_family};
use crate::ui::ActivationExt;
use raku_client::persistence::{DEFAULT_CODE_FONT_SIZE, TranscriptFontSize};

gpui::actions!(
    raku_settings,
    [CloseSettings, NextSettingsFocus, PreviousSettingsFocus]
);

const SELECTOR_WIDTH: Pixels = px(180.0);
const SETTINGS_CONTENT_MAX_WIDTH: f32 = 760.0;
const SETTINGS_WINDOW_WIDTH: f32 = 860.0;
const SETTINGS_WINDOW_HEIGHT: f32 = 680.0;
// A 14pt traffic light sits centered in the same row as the page heading.
const SETTINGS_HEADER_HEIGHT: f32 = 52.0;
const TRAFFIC_LIGHT_INSET: f32 = (SETTINGS_HEADER_HEIGHT - 14.0) / 2.0;
const SETTINGS_CONTEXT: &str = "Settings";

#[derive(Clone, Copy)]
enum FontTarget {
    Interface,
    Transcript,
    Code,
    Fallback,
}

/// The remaining settings sections, in navigation order.
const SETTINGS_PAGES: [(SettingsPage, &str, &str); 7] = [
    (
        SettingsPage::Appearance,
        "settings.appearance",
        "icons/appearance.svg",
    ),
    (
        SettingsPage::Providers,
        "settings.providers",
        "icons/bot.svg",
    ),
    (
        SettingsPage::SideChat,
        "side_chat.settings_title",
        "icons/ant/messages.svg",
    ),
    (
        SettingsPage::Subagents,
        "subagent.settings_title",
        "icons/bot.svg",
    ),
    (
        SettingsPage::TextGeneration,
        "text_generation.settings_title",
        "icons/sparkle.svg",
    ),
    (SettingsPage::Skills, "settings.skills", "icons/package.svg"),
    (
        SettingsPage::Backups,
        "settings.backups",
        "icons/cloud-upload.svg",
    ),
];

/// Bind dismissal and focus traversal for the settings window.
pub fn init(cx: &mut App) {
    use gpui::KeyBinding;
    cx.bind_keys([
        KeyBinding::new("ctrl-secondary-d", LookUp, Some(SETTINGS_CONTEXT)),
        KeyBinding::new("escape", CloseSettings, Some(SETTINGS_CONTEXT)),
        KeyBinding::new("tab", NextSettingsFocus, Some(SETTINGS_CONTEXT)),
        KeyBinding::new("shift-tab", PreviousSettingsFocus, Some(SETTINGS_CONTEXT)),
    ]);
}

/// Settings sections available in this build.
pub(super) fn visible_settings_pages() -> impl Iterator<Item = (SettingsPage, String, &'static str)>
{
    SETTINGS_PAGES
        .into_iter()
        .map(|(page, label_key, icon)| (page, crate::i18n::translate(label_key), icon))
}

fn selector_chip(trigger: MenuChip, handle: &ContextMenuHandle) -> MenuChip {
    trigger
        .outlined()
        .selected(handle.is_open())
        .flex_none()
        .w(SELECTOR_WIDTH)
        .justify_between()
}

/// Align the option list with its field, independent of label length.
pub(super) fn dropdown(
    trigger: MenuChip,
    menu_id: &'static str,
    handle: &ContextMenuHandle,
    items: impl Fn(&mut App) -> Vec<MenuItem> + 'static,
) -> AnyElement {
    crate::ui::menu::scrollable_dropdown_menu_with_priority(
        selector_chip(trigger, handle),
        menu_id,
        handle,
        MenuAlign::BelowRight,
        1,
        SELECTOR_WIDTH,
        items,
    )
}

/// The window owns its focus and listeners. Preferences and editor state
/// stay with the workspace so changes take effect in both windows immediately.
pub(super) struct SettingsWindow {
    workspace: WeakEntity<Raku>,
}

impl SettingsWindow {
    fn new(workspace: Entity<Raku>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_rem_size(px(raku_client::persistence::DEFAULT_UI_FONT_SIZE));
        let preference = workspace.read(cx).state.theme;
        crate::theme::apply_theme_preference(preference, window, cx);
        let focus = workspace.read(cx).settings_focus.clone();
        window.focus(&focus, cx);
        for input in workspace.read(cx).settings_inputs() {
            input.update(cx, |input, cx| input.attach_to_window(window, cx));
        }
        let weak = workspace.downgrade();
        crate::platform::install_quick_look_handler(window, cx, move |position, window, cx| {
            weak.upgrade()?
                .read(cx)
                .resolve_look_up_at(position, window, cx)
        });
        cx.on_focus_lost(window, move |_, window, cx| window.focus(&focus, cx))
            .detach();
        cx.observe(&workspace, |_, workspace, cx| {
            if !workspace.read(cx).panels_sliding() {
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            let _ = this.workspace.update(cx, |raku, cx| {
                raku.settings_active = window.is_window_active();
                if raku.settings_active {
                    if raku.settings_page == SettingsPage::Skills {
                        raku.ensure_skills_catalog(true, cx);
                    }
                    // Catches a CLI installed or signed in to elsewhere.
                    if raku.settings_page == SettingsPage::Providers {
                        raku.refresh_provider_detection(None);
                    }
                } else {
                    raku.commit_settings_edits(cx);
                }
                cx.notify();
            });
        })
        .detach();
        let handle = window.window_handle();
        cx.on_release(move |this, cx| {
            crate::platform::remove_quick_look_handler(handle);
            let _ = this.workspace.update(cx, |raku, cx| {
                raku.commit_settings_edits(cx);
                for input in raku.settings_inputs() {
                    input.update(cx, TextInput::detach_from_window);
                }
                raku.settings_menus.get_mut().clear();
                raku.settings_active = false;
                raku.settings_page = SettingsPage::Appearance;
                raku.settings_scroll.set_offset(Point::default());
                cx.notify();
            });
        })
        .detach();
        Self {
            workspace: workspace.downgrade(),
        }
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.workspace
            .update(cx, |raku, cx| raku.render_settings_window(cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

impl Raku {
    pub(super) fn open_settings_action(
        &mut self,
        _: &OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let display_id = window.display(cx).map(|display| display.id());
        let workspace = cx.entity();
        // Opening a window draws it synchronously. Release the workspace
        // update first, since that initial draw reads the shared settings.
        cx.defer(move |cx| {
            if let Some(existing) = cx
                .windows()
                .into_iter()
                .find_map(|handle| handle.downcast::<SettingsWindow>())
            {
                let _ = existing.update(cx, |_, window, _| window.activate_window());
                return;
            }
            let bounds = Bounds::centered(
                display_id,
                gpui::size(px(SETTINGS_WINDOW_WIDTH), px(SETTINGS_WINDOW_HEIGHT)),
                cx,
            );
            let options = gpui::WindowOptions {
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(tr!("common.settings").into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(
                        px(TRAFFIC_LIGHT_INSET),
                        px(TRAFFIC_LIGHT_INSET),
                    )),
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(720.0), px(460.0))),
                display_id,
                ..Default::default()
            };
            if let Err(error) = cx.open_window(options, |window, cx| {
                cx.new(|cx| SettingsWindow::new(workspace.clone(), window, cx))
            }) {
                workspace.update(cx, |raku, cx| {
                    raku.show_toast(error.to_string());
                    cx.notify();
                });
            }
        });
    }

    fn settings_inputs(&self) -> [Entity<TextInput>; 7] {
        [
            self.skills_search.clone(),
            self.provider_path_input.clone(),
            self.provider_prompts.provider_text.clone(),
            self.provider_prompts.model_text.clone(),
            self.subagents.settings.name.clone(),
            self.subagents.settings.description.clone(),
            self.subagents.settings.instructions.clone(),
        ]
    }

    // Workspace menus also manage composer focus and webview visibility.
    // Settings dropdowns must never participate in that registry.
    pub(super) fn settings_menu_handle(
        &self,
        id: impl Into<SharedString>,
        cx: &mut App,
    ) -> ContextMenuHandle {
        self.settings_menus
            .borrow_mut()
            .entry(id.into())
            .or_insert_with(|| ContextMenuHandle::new(cx))
            .clone()
    }

    fn commit_settings_edits(&mut self, cx: &mut Context<Self>) {
        self.commit_subagent_settings(cx);
        self.commit_provider_prompts(cx);
    }

    pub(super) fn open_settings_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        self.commit_settings_edits(cx);
        self.settings_page = page;
        // Each page starts at its own top; a scroll position carried over
        // from the previous page would land mid-content.
        self.settings_scroll.set_offset(gpui::Point::default());
        if page == SettingsPage::Skills {
            self.ensure_skills_catalog(false, cx);
        }
        if page == SettingsPage::Providers {
            self.refresh_provider_detection(None);
            self.check_provider_updates(cx);
        }
        if page == SettingsPage::Backups {
            self.refresh_backups(cx);
        }
        cx.notify();
    }

    fn render_settings_window(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let toast = self
            .settings_active
            .then(|| self.render_active_toast(cx))
            .flatten();
        div()
            .id("settings-window")
            .key_context(SETTINGS_CONTEXT)
            .track_focus(&self.settings_focus)
            .tab_index(0)
            .tab_group()
            .tab_stop(false)
            .on_action(|_: &CloseSettings, window, _| window.remove_window())
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .on_action(|_: &OpenSettings, window, _| window.activate_window())
            .on_action(|_: &NextSettingsFocus, window, cx| window.focus_next(cx))
            .on_action(|_: &PreviousSettingsFocus, window, cx| window.focus_prev(cx))
            .on_action(cx.listener(Self::look_up_action))
            .on_mouse_pressure(cx.listener(Self::mouse_pressure_look_up))
            .size_full()
            .relative()
            .flex()
            .font(self.fonts.interface_font())
            .text_color(theme.text)
            .bg(theme.surface)
            .child(self.render_settings_sidebar(cx))
            .child(self.render_settings_content(cx))
            .children(toast)
            .into_any_element()
    }

    fn render_settings_sidebar(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let current_page = self.settings_page;
        let mut navigation = div().flex().flex_col().gap(px(3.0));
        for (page, label, icon_path) in visible_settings_pages() {
            let selected = current_page == page;
            navigation = navigation.child(
                div()
                    .id(SharedString::from(format!(
                        "settings-tab-{}",
                        page as usize
                    )))
                    .track_focus(&self.settings_tab_focus[page as usize])
                    .tab_index(0)
                    .h(px(36.0))
                    .px(px(10.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_default()
                    .text_size(sp(13.0))
                    .text_color(if selected {
                        theme.text
                    } else if theme.is_dark {
                        theme.text_secondary
                    } else {
                        theme.text.opacity(0.82)
                    })
                    .focus_ring(theme)
                    .when(selected, |style| style.bg(theme.sidebar_item_background))
                    .when(!selected, |style| {
                        style.hover(|style| style.bg(theme.sidebar_item_hover))
                    })
                    .active(|style| style.bg(theme.sidebar_item_background))
                    .child(icon(icon_path, 15.0, theme.text_tertiary))
                    .child(label)
                    .on_activation(cx, move |this, window, cx| {
                        this.open_settings_page(page, cx);
                        window.focus(&this.settings_tab_focus[page as usize], cx);
                    })
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        let key = event.keystroke.key.as_str();
                        if matches!(key, "up" | "down" | "home" | "end")
                            && !event.keystroke.modifiers.modified()
                        {
                            if matches!(key, "home" | "end") {
                                let pages = visible_settings_pages()
                                    .map(|(page, ..)| page)
                                    .collect::<Vec<_>>();
                                if let Some(page) = if key == "home" {
                                    pages.first()
                                } else {
                                    pages.last()
                                } {
                                    this.open_settings_page(*page, cx);
                                }
                            } else {
                                this.cycle_settings_page(key, cx);
                            }
                            window.focus(&this.settings_tab_focus[this.settings_page as usize], cx);
                            cx.stop_propagation();
                        }
                    })),
            );
        }
        div()
            .tab_index(0)
            .tab_group()
            .tab_stop(false)
            .w(px(184.0))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(theme.sidebar)
            // Leave the entire native drag region clear of navigation targets.
            .pt(px(SETTINGS_HEADER_HEIGHT))
            .pb(px(12.0))
            .child(
                div()
                    .id("settings-navigation")
                    .min_h_0()
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(10.0))
                    .child(navigation),
            )
    }

    /// Move through the remaining settings tabs, wrapping at both ends.
    fn cycle_settings_page(&mut self, key: &str, cx: &mut Context<Self>) {
        let pages = visible_settings_pages()
            .map(|(page, ..)| page)
            .collect::<Vec<_>>();
        let current_page = self.settings_page;
        let current = pages.iter().position(|page| *page == current_page);
        let Some(next) = next_picker_highlight(current, pages.len(), key) else {
            return;
        };
        self.open_settings_page(pages[next], cx);
    }

    fn render_settings_content(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let page = self.settings_page;
        let title = match page {
            SettingsPage::Appearance => tr!("settings.appearance"),
            SettingsPage::Providers => tr!("settings.providers"),
            SettingsPage::Skills => tr!("settings.skills"),
            SettingsPage::Backups => tr!("settings.backups"),
            SettingsPage::SideChat => tr!("side_chat.settings_title"),
            SettingsPage::Subagents => tr!("subagent.settings_title"),
            SettingsPage::TextGeneration => tr!("text_generation.settings_title"),
        };
        let header = div()
            .h(px(SETTINGS_HEADER_HEIGHT))
            .flex_none()
            .px(px(24.0))
            .flex()
            .items_center()
            .text_size(sp(16.0))
            .font_weight(FontWeight::MEDIUM)
            .child(title);
        let content = if page == SettingsPage::Skills {
            div()
                .flex_1()
                .min_h_0()
                .child(self.render_skills_settings(cx))
        } else {
            let inner = div()
                .w_full()
                .max_w(px(SETTINGS_CONTENT_MAX_WIDTH))
                .mx_auto()
                .child(match page {
                    SettingsPage::Appearance => self.render_appearance_settings(cx),
                    SettingsPage::Providers => self.render_providers_settings(cx),
                    SettingsPage::Backups => self.render_backup_settings(cx),
                    SettingsPage::SideChat => self.render_side_chat_settings(cx),
                    SettingsPage::Subagents => self.render_subagent_settings(cx),
                    SettingsPage::TextGeneration => self.render_text_generation_settings(cx),
                    SettingsPage::Skills => unreachable!(),
                });
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(
                    div()
                        .id("settings-content-scroll")
                        .size_full()
                        .px(px(24.0))
                        .overflow_y_scroll()
                        .track_scroll(&self.settings_scroll)
                        .pb(px(24.0))
                        .child(inner),
                )
                .child(scrollbar::vertical(
                    &self.settings_scroll,
                    &self.settings_scrollbar,
                ))
        };
        div()
            .flex_1()
            .h_full()
            .min_w_0()
            .flex()
            .flex_col()
            .tab_index(1)
            .tab_group()
            .tab_stop(false)
            .border_l_1()
            .border_color(theme.sidebar_border)
            .bg(theme.surface)
            .child(header)
            .child(content)
    }

    fn render_appearance_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let selected_theme = self.state.theme;
        let selected_language = self.state.language;
        let selected_quick_entry_shortcut = self.state.quick_entry_shortcut;
        let interface_font_selector = self.render_font_selector(FontTarget::Interface, cx);
        let transcript_font_selector = self.render_font_selector(FontTarget::Transcript, cx);
        let code_font_selector = self.render_font_selector(FontTarget::Code, cx);
        let fallback_font_selector = self.render_font_selector(FontTarget::Fallback, cx);
        let weak = cx.entity().downgrade();
        let theme_handle = self.settings_menu_handle("theme-selector", cx);
        let theme_selector = dropdown(
            MenuChip::new("theme-selector").label(selected_theme.label()),
            "theme-selector-menu",
            &theme_handle,
            move |_| {
                ThemePreference::ALL
                    .into_iter()
                    .map(|preference| {
                        let weak = weak.clone();
                        MenuItem::new(preference.label(), move |window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_theme_preference(preference, window, cx);
                            });
                        })
                        .selected(preference == selected_theme)
                    })
                    .collect()
            },
        );

        let selected_transcript_font_size = self.state.transcript_font_size;
        let weak = cx.entity().downgrade();
        let transcript_font_size_handle =
            self.settings_menu_handle("transcript-font-size-selector", cx);
        let transcript_font_size_selector = dropdown(
            MenuChip::new("transcript-font-size-selector")
                .label(font_size_label(selected_transcript_font_size)),
            "transcript-font-size-selector-menu",
            &transcript_font_size_handle,
            move |_| {
                TranscriptFontSize::ALL
                    .into_iter()
                    .map(|size| {
                        let weak = weak.clone();
                        MenuItem::new(font_size_label(size), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_transcript_font_size(size, cx);
                            });
                        })
                        .selected(size == selected_transcript_font_size)
                    })
                    .collect()
            },
        );

        let selected_code_font_size = self.state.code_font_size;
        let weak = cx.entity().downgrade();
        let code_font_size_handle = self.settings_menu_handle("code-font-size-selector", cx);
        let code_font_size_selector = dropdown(
            MenuChip::new("code-font-size-selector")
                .label(code_font_size_label(selected_code_font_size)),
            "code-font-size-selector-menu",
            &code_font_size_handle,
            move |_| {
                TranscriptFontSize::ALL
                    .into_iter()
                    .map(|size| {
                        let weak = weak.clone();
                        let pixels = code_font_size_px(size);
                        MenuItem::new(font_size_label(size), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_code_font_size(pixels, cx);
                            });
                        })
                        .selected(pixels == selected_code_font_size)
                    })
                    .collect()
            },
        );

        let weak = cx.entity().downgrade();
        let quick_entry_handle = self.settings_menu_handle("quick-entry-shortcut-selector", cx);
        let quick_entry_selector = dropdown(
            MenuChip::new("quick-entry-shortcut-selector")
                .label(selected_quick_entry_shortcut.label()),
            "quick-entry-shortcut-selector-menu",
            &quick_entry_handle,
            move |_| {
                crate::persistence::QuickEntryShortcut::ALL
                    .into_iter()
                    .map(|shortcut| {
                        let weak = weak.clone();
                        MenuItem::new(shortcut.label(), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_quick_entry_shortcut(shortcut, cx);
                            });
                        })
                        .selected(shortcut == selected_quick_entry_shortcut)
                    })
                    .collect()
            },
        );

        let weak = cx.entity().downgrade();
        let language_handle = self.settings_menu_handle("language-selector", cx);
        let language_selector = dropdown(
            MenuChip::new("language-selector").label(selected_language.label()),
            "language-selector-menu",
            &language_handle,
            move |_| {
                crate::i18n::AppLanguage::ALL
                    .into_iter()
                    .map(|language| {
                        let weak = weak.clone();
                        MenuItem::new(language.label(), move |window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_language(language, window, cx);
                            });
                        })
                        .selected(language == selected_language)
                    })
                    .collect()
            },
        );

        div()
            .mt(px(15.0))
            .w_full()
            .flex()
            .flex_col()
            .rounded(px(13.0))
            .overflow_hidden()
            .bg(theme.settings_card())
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(sp(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("settings.theme")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("settings.theme_description")),
                            ),
                    )
                    .child(theme_selector),
            )
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(sp(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("language.title")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("language.description")),
                            ),
                    )
                    .child(language_selector),
            )
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(self.render_font_setting_row(
                tr!("settings.interface_font"),
                tr!("settings.interface_font_description"),
                interface_font_selector,
                theme,
            ))
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(self.render_font_setting_row(
                tr!("settings.transcript_font"),
                tr!("settings.transcript_font_description"),
                transcript_font_selector,
                theme,
            ))
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(self.render_font_setting_row(
                tr!("settings.fallback_font"),
                tr!("settings.fallback_font_description"),
                fallback_font_selector,
                theme,
            ))
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(sp(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("settings.transcript_font_size")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("settings.transcript_font_size_description")),
                            ),
                    )
                    .child(transcript_font_size_selector),
            )
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(self.render_font_setting_row(
                tr!("settings.code_font"),
                tr!("settings.code_font_description"),
                code_font_selector,
                theme,
            ))
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(sp(13.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("settings.code_font_size")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("settings.code_font_size_description")),
                            ),
                    )
                    .child(code_font_size_selector),
            )
            .child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
            .child(self.render_font_setting_row(
                tr!("quick_entry.settings_title"),
                tr!("quick_entry.settings_description"),
                quick_entry_selector,
                theme,
            ))
            .into_any_element()
    }

    fn render_font_setting_row(
        &self,
        label: String,
        description: String,
        selector: AnyElement,
        theme: Theme,
    ) -> Div {
        div()
            .w_full()
            .min_h(px(60.0))
            .px(px(20.0))
            .py(px(12.0))
            .flex()
            .items_center()
            .gap(px(24.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(sp(13.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(label),
                    )
                    .child(
                        div()
                            .mt(px(5.0))
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .line_height(sp(18.0))
                            .text_color(theme.text_secondary)
                            .child(description),
                    ),
            )
            .child(selector)
    }

    fn render_font_selector(&self, target: FontTarget, cx: &mut Context<Self>) -> AnyElement {
        let (id, list) = match target {
            FontTarget::Interface => ("interface-font-selector", &self.font_menu_lists[0]),
            FontTarget::Transcript => ("transcript-font-selector", &self.font_menu_lists[1]),
            FontTarget::Code => ("code-font-selector", &self.code_font_menu_list),
            FontTarget::Fallback => ("fallback-font-selector", &self.font_menu_lists[2]),
        };
        let families = match target {
            FontTarget::Code => &self.code_font_families,
            _ => &self.font_families,
        };
        let (special_label, selected_index, label) = match target {
            FontTarget::Interface | FontTarget::Transcript => {
                let selected = match target {
                    FontTarget::Interface => &self.fonts.interface,
                    _ => &self.fonts.transcript,
                };
                let selected = (selected.as_ref() != ".SystemUIFont").then_some(selected);
                (
                    tr!("settings.font_system"),
                    selected.map_or(Some(0), |family| {
                        self.font_family_indexes.get(family).copied()
                    }),
                    selected
                        .cloned()
                        .unwrap_or_else(|| tr!("settings.font_system").into()),
                )
            }
            FontTarget::Code => {
                let index = if self.fonts.code == DEFAULT_CODE_FAMILY {
                    Some(0)
                } else {
                    self.code_font_family_indexes.get(&self.fonts.code).copied()
                };
                (
                    DEFAULT_CODE_FAMILY.to_owned(),
                    index,
                    self.fonts.code.clone(),
                )
            }
            FontTarget::Fallback => {
                let selected = self.state.fallback_font.as_ref();
                (
                    tr!("settings.font_auto"),
                    selected.map_or(Some(0), |family| {
                        self.font_family_indexes.get(family.as_str()).copied()
                    }),
                    selected
                        .map(|family| SharedString::from(family.clone()))
                        .unwrap_or_else(|| {
                            format!(
                                "{} · {}",
                                tr!("settings.font_auto"),
                                self.fonts.fallback_family
                            )
                            .into()
                        }),
                )
            }
        };
        let handle = self.settings_menu_handle(id, cx);
        let weak = cx.entity().downgrade();
        crate::ui::menu::font_dropdown_menu(
            selector_chip(MenuChip::new(id).label(label), &handle),
            &handle,
            families.clone(),
            special_label.into(),
            selected_index,
            list.clone(),
            move |family, _, cx| {
                let _ = weak.update(cx, |this, cx| this.set_font(target, family, cx));
            },
        )
    }

    pub(super) fn load_font_families(&mut self, cx: &mut Context<Self>) {
        let source = cx.try_global::<crate::theme::FontSource>().cloned();
        let text_system = cx.text_system().clone();
        let task = cx.background_executor().spawn(async move {
            let mut fonts = source.map_or_else(
                || text_system.all_font_names(),
                |source| source.0.all_font_names(),
            );
            fonts.retain(|font| !font.starts_with('.') && !font.trim().is_empty());
            fonts.sort_by_cached_key(|font| font.to_lowercase());
            fonts.dedup();
            let fonts = fonts
                .into_iter()
                .map(SharedString::from)
                .collect::<Vec<_>>();
            // The first row is reserved for each menu's default.
            let indexes = |families: &[SharedString]| {
                families
                    .iter()
                    .enumerate()
                    .map(|(index, family)| (family.clone(), index + 1))
                    .collect::<HashMap<_, _>>()
            };
            let code_fonts = fonts
                .iter()
                .filter(|name| name.as_ref() != DEFAULT_CODE_FAMILY && is_code_font_family(name))
                .cloned()
                .collect::<Vec<_>>();
            (indexes(&fonts), fonts, indexes(&code_fonts), code_fonts)
        });
        cx.spawn(async move |this, cx| {
            let (indexes, fonts, code_indexes, code_fonts) = task.await;
            let _ = this.update(cx, |this, cx| {
                for list in &this.font_menu_lists {
                    crate::ui::menu::reset_font_menu_list(list, fonts.len());
                }
                crate::ui::menu::reset_font_menu_list(&this.code_font_menu_list, code_fonts.len());
                this.code_font_families = Rc::new(code_fonts);
                this.code_font_family_indexes = code_indexes;
                this.font_families = Rc::new(fonts);
                this.font_family_indexes = indexes;
                cx.notify();
            });
        })
        .detach();
    }

    fn set_font(&mut self, target: FontTarget, family: Option<String>, cx: &mut Context<Self>) {
        let preference = match target {
            FontTarget::Interface => &mut self.state.interface_font,
            FontTarget::Transcript => &mut self.state.transcript_font,
            FontTarget::Code => &mut self.state.code_font,
            FontTarget::Fallback => &mut self.state.fallback_font,
        };
        if *preference == family {
            return;
        }
        *preference = family;
        self.fonts = crate::theme::Fonts::new(
            self.state.interface_font.as_deref(),
            self.state.transcript_font.as_deref(),
            self.state.code_font.as_deref(),
            self.state.fallback_font.as_deref(),
            self.state.language,
            cx,
        );
        self.fonts_generation = self.fonts_generation.wrapping_add(1);
        cx.set_global(self.fonts.clone());
        self.remeasure_font_sized_surfaces(cx);
        self.save();
        cx.refresh_windows();
        cx.notify();
    }

    fn set_transcript_font_size(&mut self, size: TranscriptFontSize, cx: &mut Context<Self>) {
        if self.state.transcript_font_size == size {
            return;
        }
        self.state.transcript_font_size = size;
        // The composer's text follows the transcript's.
        let text_size = px(size.px());
        self.composer
            .update(cx, |composer, cx| composer.set_text_size(text_size, cx));
        self.remeasure_font_sized_surfaces(cx);
        self.save();
        cx.notify();
    }

    fn set_code_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let size = raku_client::persistence::sanitized_code_font_size(size);
        if self.state.code_font_size == size {
            return;
        }
        self.state.code_font_size = size;
        self.remeasure_font_sized_surfaces(cx);
        self.save();
        cx.notify();
    }

    /// Drop every cached row height that a font family or size participates in. The
    /// virtualized lists remember measured heights, so a stale entry would
    /// misplace scroll anchors until the row happened to remeasure. The
    /// sidebar list keeps its uniform row height and needs no reset.
    fn remeasure_font_sized_surfaces(&self, cx: &mut App) {
        self.transcript_row_heights.borrow_mut().clear();
        self.reset_transcript_rows(self.transcript_row_count());
        self.right_panel
            .read(cx)
            .remeasure_font_sized_surfaces(self.state.code_font_size);
        self.remeasure_skills_list();
        self.remeasure_side_chat_rows();
    }

    fn render_providers_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let mut rows = div().mt(px(4.0)).flex().flex_col();
        let provider_count = ProviderKind::ALL.len();
        for (index, kind) in ProviderKind::ALL.into_iter().enumerate() {
            let probe = self.provider_probe(kind);
            let installed = probe.is_some_and(|probe| probe.installed);
            let binary_path = probe
                .filter(|probe| probe.installed)
                .and_then(|probe| probe.path.as_deref())
                .map(|path| abbreviate_home_path(path, self.home_directory.as_deref()));
            let model_count = probe.map(|probe| probe.models.len()).unwrap_or(0);
            let version = self
                .provider_versions
                .get(&kind)
                .and_then(|version| version.clone());
            let disabled = self.state.disabled_providers.contains(&kind);

            let dot_color = if !installed {
                theme.text_ghost
            } else if disabled {
                theme.warning
            } else {
                theme.success
            };

            let detail: AnyElement = if installed {
                let mut parts = Vec::new();
                if let Some(path) = binary_path {
                    parts.push(path);
                }
                if disabled {
                    parts.push(tr!("providers.disabled_for_new_tasks"));
                } else if model_count > 0 {
                    parts.push(if model_count == 1 {
                        tr!("providers.model_count_one", count = model_count)
                    } else {
                        tr!("providers.model_count_many", count = model_count)
                    });
                }
                div()
                    .truncate()
                    .child(SharedString::from(parts.join("  ·  ")))
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .items_baseline()
                    .child(SharedString::from(tr!(
                        "providers.not_detected_as",
                        command = kind.command()
                    )))
                    .into_any_element()
            };

            let toggle_on = !disabled;
            let toggle = toggle_switch(
                SharedString::from(format!("provider-enabled-{}", kind.id())),
                toggle_on,
                false,
                theme,
                cx,
                move |this, _, cx| this.set_provider_enabled(kind, disabled, cx),
            );

            let expanded = self.expanded_provider_settings == Some(kind);
            let expand_button = icon_button(
                SharedString::from(format!("provider-expand-{}", kind.id())),
                if expanded {
                    "icons/chevron-down.svg"
                } else {
                    "icons/chevron-right.svg"
                },
                theme,
            )
            .tab_index(0)
            .focus_ring(theme)
            .on_activation(cx, move |this, window, cx| {
                this.toggle_provider_expanded(kind, window, cx);
            });

            let header = div()
                .flex()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .relative()
                        .w(px(30.0))
                        .h(px(30.0))
                        .flex_none()
                        .rounded(px(7.0))
                        .bg(theme.overlay)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(provider_mark(
                            kind,
                            16.0,
                            provider_color(&theme, kind).opacity(if installed { 1.0 } else { 0.5 }),
                        ))
                        .child(
                            div()
                                .absolute()
                                .bottom(px(-2.0))
                                .right(px(-2.0))
                                .w(px(10.0))
                                .h(px(10.0))
                                .rounded_full()
                                .border_2()
                                .border_color(theme.settings_card())
                                .bg(dot_color),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(px(7.0))
                                .child(
                                    div()
                                        .text_size(sp(SMALL_UI_FONT_SIZE))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if installed {
                                            theme.text
                                        } else {
                                            theme.text_secondary
                                        })
                                        .child(kind.display_name()),
                                )
                                .when_some(version, |element, version| {
                                    element.child(
                                        div()
                                            .font_family(crate::md::render::MONO_FAMILY)
                                            .text_size(sp(SMALL_UI_FONT_SIZE))
                                            .text_color(theme.text_tertiary)
                                            .child(SharedString::from(format!("v{version}"))),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .mt(px(3.0))
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .text_color(theme.text_tertiary)
                                .child(detail),
                        ),
                )
                .children(self.render_provider_update(kind, theme, cx))
                .child(expand_button)
                .when(installed, |element| element.child(toggle));

            rows = rows.child(
                div()
                    .py(px(11.0))
                    .flex()
                    .flex_col()
                    .when(index + 1 != provider_count, |element| {
                        element.border_b_1().border_color(theme.border)
                    })
                    .child(header)
                    .when(expanded, |element| {
                        element.child(self.render_provider_expanded_settings(kind, theme, cx))
                    }),
            );
        }

        div()
            .mt(px(15.0))
            .w_full()
            .px(px(20.0))
            .py(px(14.0))
            .rounded(px(13.0))
            .bg(theme.settings_card())
            .child(
                div()
                    .text_size(sp(13.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("providers.coding_agents")),
            )
            .child(
                div()
                    .mt(px(5.0))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(18.0))
                    .text_color(theme.text_secondary)
                    .child(tr!("providers.description")),
            )
            .child(rows)
            .into_any_element()
    }

    /// The row's update button, shown while a newer CLI release is available
    /// or being installed.
    fn render_provider_update(
        &self,
        kind: ProviderKind,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let updating = self.provider_updating(kind);
        let label = if updating {
            tr!("updater.updating")
        } else {
            tr!(
                "providers.update_to",
                version = self.available_provider_update(kind)?
            )
        };
        Some(
            div()
                .id(SharedString::from(format!("provider-update-{}", kind.id())))
                .role(gpui::Role::Button)
                .aria_label(label.clone())
                // Stays in the tab order while updating so focus holds still.
                .tab_index(0)
                .focus_ring(theme)
                .h(px(28.0))
                .px(px(11.0))
                .flex_none()
                .rounded(px(7.0))
                .border_1()
                .border_color(theme.border_strong)
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_secondary)
                .when(!updating, |button| {
                    button.hover(|style| style.bg(theme.overlay))
                })
                .child(if updating {
                    motion::spin_slow(icon("icons/loader-circle.svg", 11.0, theme.text_tertiary))
                } else {
                    icon("icons/download.svg", 11.0, theme.accent).into_any_element()
                })
                .child(label)
                .on_activation(cx, move |this, _, cx| this.update_provider(kind, cx)),
        )
    }

    /// The expanded row's settings body: the binary override for this
    /// provider, with the detection result as its caption, then its custom
    /// system prompts.
    fn render_provider_expanded_settings(
        &self,
        kind: ProviderKind,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let override_value = self.state.provider_binary_overrides.get(&kind).cloned();
        let full_path = self
            .provider_probe(kind)
            .filter(|probe| probe.installed)
            .and_then(|probe| probe.path.as_ref())
            .map(|path| path.display().to_string());

        let caption = match (&override_value, full_path) {
            (Some(_), Some(path)) => tr!("providers.using_override", path = path),
            (Some(_), None) => tr!("providers.invalid_override"),
            (None, Some(path)) => tr!("providers.detected_at", path = path),
            (None, None) => tr!("providers.searches_path", command = kind.command()),
        };

        let reset = div()
            .id(SharedString::from(format!(
                "provider-path-reset-{}",
                kind.id()
            )))
            .tab_index(0)
            .focus_ring(theme)
            .h(px(29.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(theme.border_strong)
            .flex()
            .flex_none()
            .items_center()
            .cursor_default()
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .text_color(theme.text_secondary)
            .hover(|element| element.bg(theme.overlay))
            .child(tr!("common.reset"))
            .on_activation(cx, |this, _, cx| {
                this.provider_path_input
                    .update(cx, |input, cx| input.clear(cx));
                this.apply_provider_path_override(cx);
            });

        div()
            .mt(px(10.0))
            .pl(px(42.0))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("providers.binary_path")),
            )
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(15.0))
                    .text_color(theme.text_tertiary)
                    .child(SharedString::from(tr!(
                        "providers.binary_path_description",
                        provider = kind.short_name()
                    ))),
            )
            .child(
                div()
                    .mt(px(3.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        TextField::new(
                            SharedString::from(format!("provider-path-field-{}", kind.id())),
                            self.provider_path_input.clone(),
                        )
                        .flex_1()
                        .max_w(px(430.0)),
                    )
                    .when(override_value.is_some(), |element| element.child(reset)),
            )
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_ghost)
                    .child(SharedString::from(caption)),
            )
            .child(self.render_provider_prompt_settings(kind, theme, cx))
    }

    fn toggle_provider_expanded(
        &mut self,
        provider: ProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Commit any pending edit for the previously expanded provider before
        // the inputs are handed to another row.
        self.apply_provider_path_override(cx);
        self.commit_provider_prompts(cx);
        if self.expanded_provider_settings == Some(provider) {
            self.expanded_provider_settings = None;
        } else {
            self.expanded_provider_settings = Some(provider);
            self.load_provider_prompt_editor(provider, cx);
            let override_value = self
                .state
                .provider_binary_overrides
                .get(&provider)
                .cloned()
                .unwrap_or_default();
            self.provider_path_input
                .update(cx, |input, cx| input.set_content(override_value, cx));
            let focus = self.provider_path_input.read(cx).focus();
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    /// Commit the binary override edit for the expanded provider: empty means
    /// detect from PATH. Re-detects that provider and refreshes every catalog
    /// keyed by the executable path.
    pub(super) fn apply_provider_path_override(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.expanded_provider_settings else {
            return;
        };
        let text = self
            .provider_path_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        let current = self
            .state
            .provider_binary_overrides
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        if text == current {
            return;
        }
        if text.is_empty() {
            self.state.provider_binary_overrides.remove(&provider);
        } else {
            self.state.provider_binary_overrides.insert(provider, text);
        }
        self.save();
        self.refresh_provider_detection(Some(provider));
        self.refresh_composer_sources(cx);
        cx.notify();
    }

    /// Providers switched off here stop offering models to new sessions;
    /// sessions already locked to them keep working.
    fn set_provider_enabled(
        &mut self,
        provider: ProviderKind,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if enabled {
            self.state
                .disabled_providers
                .retain(|kind| *kind != provider);
        } else if !self.state.disabled_providers.contains(&provider) {
            self.state.disabled_providers.push(provider);
        }
        if !enabled
            && let Some(fallback) = ProviderKind::ALL
                .into_iter()
                .find(|kind| self.provider_enabled(*kind))
        {
            // New work must land somewhere usable: move the new-session
            // default and any unstarted drafts off the switched-off provider.
            // The remembered model belongs to the old provider, so it resets
            // with it.
            self.state.replace_new_session_provider(provider, fallback);
            let draft_ids = self
                .state
                .sessions
                .iter()
                .filter(|session| session.provider == provider && session.is_task_draft())
                .map(|session| session.id)
                .collect::<Vec<_>>();
            for id in draft_ids {
                if let Some(session) = self.state.session_mut(id) {
                    session.provider = fallback;
                    session.model = None;
                    session.reasoning_effort = None;
                    session.service_tier = None;
                    session.context_window = None;
                }
            }
        }
        self.refresh_open_model_picker(cx);
        self.save();
        cx.notify();
    }

    fn set_quick_entry_shortcut(
        &mut self,
        shortcut: crate::persistence::QuickEntryShortcut,
        cx: &mut Context<Self>,
    ) {
        if self.state.quick_entry_shortcut == shortcut {
            return;
        }
        let registered = crate::platform::register_quick_entry_hotkey(shortcut.carbon_hotkey());
        if shortcut.carbon_hotkey().is_some() && !registered {
            self.show_toast(tr!("quick_entry.shortcut_failed"));
            cx.notify();
            return;
        }
        let previous = std::mem::replace(&mut self.state.quick_entry_shortcut, shortcut);
        self.rebind_quick_entry_shortcut(previous, cx);
        self.save();
        cx.notify();
    }

    fn set_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.theme == preference {
            return;
        }
        self.state.theme = preference;
        crate::theme::apply_theme_preference(preference, window, cx);
        let _ = self.window_handle.update(cx, |_, main, cx| {
            crate::theme::apply_theme_preference(preference, main, cx);
        });
        self.save();
        cx.notify();
    }

    fn set_language(
        &mut self,
        language: crate::i18n::AppLanguage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.language == language {
            return;
        }

        self.state.language = language;
        crate::i18n::set_language(language);
        // The automatic fallback follows the interface language.
        self.fonts = crate::theme::Fonts::new(
            self.state.interface_font.as_deref(),
            self.state.transcript_font.as_deref(),
            self.state.code_font.as_deref(),
            self.state.fallback_font.as_deref(),
            self.state.language,
            cx,
        );
        self.fonts_generation = self.fonts_generation.wrapping_add(1);
        cx.set_global(self.fonts.clone());
        self.remeasure_font_sized_surfaces(cx);

        self.composer.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.do_anything"), cx)
        });
        self.model_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.search_models"), cx)
        });
        self.branch_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.search_branches"), cx)
        });
        self.project_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.search_projects"), cx)
        });
        self.skills_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("skills.search"), cx)
        });
        self.provider_path_input.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.detected_automatically"), cx)
        });
        if let Some(provider) = self.expanded_provider_settings {
            // The prompt placeholders name the provider and model.
            self.commit_provider_prompts(cx);
            self.load_provider_prompt_editor(provider, cx);
        }
        self.refresh_command_palette_localized_text(cx);
        self.refresh_transcript_search_localized_text(cx);
        self.right_panel
            .update(cx, |panel, cx| panel.refresh_localized_text(cx));
        for probe in &mut self.probes {
            probe.models = crate::model_catalog::fallback_models(probe.provider);
        }
        self.assistant_footer_fingerprint.set(None);
        self.refresh_provider_detection(None);
        self.invalidate_composer_sources(cx);

        refresh_app_menus(cx);
        self.save();
        window.set_window_title(&tr!("common.settings"));
        cx.refresh_windows();
        cx.notify();
    }
}

/// Rebuild the native menus after something they display has changed.
pub(super) fn refresh_app_menus(cx: &mut App) {
    let updater_available = cx
        .try_global::<crate::updater::UpdaterState>()
        .and_then(|updater| updater.0.as_ref())
        .is_some();
    crate::set_app_menus(cx, updater_available);
}

fn font_size_label(size: TranscriptFontSize) -> String {
    match size {
        TranscriptFontSize::Small => tr!("settings.font_size_small"),
        TranscriptFontSize::Medium => tr!("settings.font_size_medium"),
        TranscriptFontSize::Large => tr!("settings.font_size_large"),
    }
    .to_string()
}

fn code_font_size_px(size: TranscriptFontSize) -> f32 {
    match size {
        TranscriptFontSize::Small => DEFAULT_CODE_FONT_SIZE - 1.0,
        TranscriptFontSize::Medium => DEFAULT_CODE_FONT_SIZE,
        TranscriptFontSize::Large => DEFAULT_CODE_FONT_SIZE + 1.0,
    }
}

fn code_font_size_label(pixels: f32) -> String {
    TranscriptFontSize::ALL
        .into_iter()
        .find(|&size| code_font_size_px(size) == pixels)
        .map(font_size_label)
        // Older settings can hold sizes outside the three presets.
        .unwrap_or_else(|| format!("{pixels} px"))
}

/// Keep the full binary path, abbreviating only the user's home directory.
fn abbreviate_home_path(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_owned(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TranscriptFontSize, abbreviate_home_path, code_font_size_label, code_font_size_px,
        font_size_label,
    };
    use std::path::Path;

    #[test]
    fn code_font_presets_keep_the_code_default_and_show_legacy_sizes() {
        assert_eq!(
            TranscriptFontSize::ALL.map(code_font_size_px),
            [12.0, 13.0, 14.0]
        );
        for size in TranscriptFontSize::ALL {
            assert_eq!(
                code_font_size_label(code_font_size_px(size)),
                font_size_label(size)
            );
        }
        assert_eq!(code_font_size_label(18.0), "18 px");
    }

    #[test]
    fn provider_paths_abbreviate_only_the_home_prefix() {
        let home = Path::new("/Users/example");

        assert_eq!(
            abbreviate_home_path(Path::new("/Users/example/.local/bin/amp"), Some(home)),
            "~/.local/bin/amp"
        );
        assert_eq!(
            abbreviate_home_path(Path::new("/opt/homebrew/bin/codex"), Some(home)),
            "/opt/homebrew/bin/codex"
        );
    }
}
