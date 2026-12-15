//! A read-only preview. Selecting a result never activates its session.
use super::*;
use crate::app::command_palette_filters::{HistoryDate, HistoryFilter};
use crate::md::render::{SearchHighlights, TextSearchMatch};
use crate::md::selection::TextKey;
use crate::ui::ActivationExt;
use crate::ui::menu::{dropdown_menu_with_priority, scrollable_dropdown_menu_with_priority};
use raku_protocol::persistence::SessionPreviewMessage;

pub(super) const FILTER_HEIGHT: f32 = 62.;

#[derive(Clone, PartialEq, Eq)]
struct PreviewKey {
    session: Uuid,
    message: Option<Uuid>,
    query: String,
}

struct PreviewRow {
    id: Uuid,
    role: MessageRole,
    time: String,
    view: MarkdownView,
    highlights: SearchHighlights,
}

enum Preview {
    Empty,
    Loading,
    Failed,
    Messages(Vec<PreviewRow>),
}

pub(super) struct SearchPanel {
    project: ContextMenuHandle,
    date: ContextMenuHandle,
    saved: FocusHandle,
    open: FocusHandle,
    body: FocusHandle,
    project_options: Rc<Vec<Option<String>>>,
    key: Option<PreviewKey>,
    generation: u64,
    preview: Preview,
    scroll: ScrollHandle,
    scrollbar: Rc<ScrollbarState>,
    selection: TranscriptSelection,
    pending_reveal: Cell<Option<usize>>,
}

/// Rows after All projects. Collapse the per-session workspaces into one
/// localized option, with a separator only when named projects follow.
fn project_filter_options(projects: &[Project], root: Option<&Path>) -> Vec<Option<String>> {
    let mut projectless = false;
    let mut names = Vec::new();
    for project in projects {
        if sidebar::sidebar_project_is_projectless(project, root) {
            projectless = true;
        } else {
            names.push(project.name.clone());
        }
    }
    names.sort_by_cached_key(|name| name.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let mut rows = Vec::with_capacity(names.len() + 2);
    if projectless {
        rows.push(Some(tr!("project.no_project_name")));
    }
    if !names.is_empty() {
        rows.push(None);
        rows.extend(names.into_iter().map(Some));
    }
    rows
}

impl SearchPanel {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            project: ContextMenuHandle::new(cx),
            date: ContextMenuHandle::new(cx),
            saved: cx.focus_handle(),
            open: cx.focus_handle(),
            body: cx.focus_handle(),
            project_options: Rc::default(),
            key: None,
            generation: 0,
            preview: Preview::Empty,
            scroll: ScrollHandle::new(),
            scrollbar: ScrollbarState::new(),
            selection: TranscriptSelection::default(),
            pending_reveal: Cell::new(None),
        }
    }

    pub(super) fn prepare(&mut self, projects: &[Project], root: Option<&Path>) {
        self.project_options = Rc::new(project_filter_options(projects, root));
    }

    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.key = None;
        self.preview = Preview::Empty;
        self.scroll = ScrollHandle::new();
        self.scrollbar.reset();
        self.selection.clear();
        self.pending_reveal.set(None);
    }

    /// A new ScrollHandle has no viewport until its first prepaint. Use the
    /// same glyph geometry that painted the highlight, accounting for wrapped
    /// lines and Markdown blocks. Saved messages can have no search terms.
    fn reveal(&self, index: usize) -> bool {
        let Preview::Messages(rows) = &self.preview else {
            return false;
        };
        let Some(row) = rows.get(index) else {
            return false;
        };
        let bounds = self.scroll.bounds();
        let offset = self.scroll.offset();
        let hit = row.highlights.active.as_ref().and_then(|active| {
            let key = TextKey::new(format!("search-preview-{}", row.id), active.ordinal);
            let registry = self.selection.registry.borrow();
            let entry = registry.entries().iter().find(|entry| entry.key == key)?;
            md::render::text_range_bounds(&entry.geometry, &active.range)
                .into_iter()
                .next()
        });
        let y = if let Some(hit) = hit {
            preview_offset(bounds, hit, offset.y, self.scroll.max_offset().y)
        } else if let Some(row) = self.scroll.bounds_for_item(index) {
            (bounds.top() - row.top()).clamp(-self.scroll.max_offset().y, px(0.))
        } else {
            return false;
        };
        if y == offset.y {
            return false;
        }
        self.scroll.set_offset(point(offset.x, y));
        true
    }

    pub(super) fn close(&mut self, window: &mut Window, cx: &mut App) {
        for menu in [&self.project, &self.date] {
            if menu.is_open() {
                menu.close(window, cx);
            }
        }
        self.clear();
    }
}

fn preview_offset(
    viewport: Bounds<Pixels>,
    hit: Bounds<Pixels>,
    current: Pixels,
    max: Pixels,
) -> Pixels {
    let target = viewport.top() + viewport.size.height * 0.28;
    (current + target - hit.top()).clamp(-max, px(0.))
}

fn prepare_rows(
    messages: Vec<SessionPreviewMessage>,
    query: &str,
) -> Vec<(SessionPreviewMessage, Vec<TextSearchMatch>)> {
    messages
        .into_iter()
        .map(|mut row| {
            if row.role == MessageRole::Assistant {
                let visible = crate::app::follow_up::split_follow_up(&row.text).0.len();
                row.text.truncate(visible);
            }
            let hits = crate::app::transcript_search::history_matches(&row.text, &[], query);
            (row, hits)
        })
        .collect()
}

impl Raku {
    pub(super) fn refresh_palette_preview(&mut self, cx: &mut Context<Self>) {
        let palette = &mut self.command_palette;
        let key = palette.results.get(palette.selected).and_then(|item| {
            let PaletteAction::SelectTask(session) = item.action else {
                return None;
            };
            (palette.view == CommandPaletteView::Search && !palette.retained_results).then(|| {
                PreviewKey {
                    session,
                    message: item.content_match.as_ref().map(|m| m.message_id),
                    query: palette.history_query.text.clone(),
                }
            })
        });
        let panel = &mut palette.panel;
        if panel.key == key {
            return;
        }
        panel.clear();
        let Some(key) = key else { return };
        let generation = panel.generation;
        let job = self
            .store
            .session_preview(key.session, key.message, key.query.clone());
        panel.key = Some(key.clone());
        panel.preview = Preview::Loading;
        cx.spawn(async move |this, cx| {
            // Coalesce key repeats and skip rows the user has already passed.
            cx.background_executor()
                .timer(Duration::from_millis(55))
                .await;
            if !this
                .read_with(cx, |this, _| {
                    this.command_palette.panel.generation == generation
                })
                .unwrap_or(false)
            {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { job().map(|messages| prepare_rows(messages, &key.query)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let panel = &mut this.command_palette.panel;
                if panel.generation != generation {
                    return;
                }
                panel.preview = match result {
                    Err(_) => Preview::Failed,
                    Ok(rows) if rows.is_empty() => Preview::Empty,
                    Ok(rows) => {
                        let mut preview = Vec::with_capacity(rows.len());
                        for (row, hits) in rows {
                            let mut view = MarkdownView::new();
                            view.set_text(&row.text, false);
                            let selected = Some(row.id) == key.message;
                            if selected {
                                panel.pending_reveal.set(Some(preview.len()));
                            }
                            preview.push(PreviewRow {
                                id: row.id,
                                role: row.role,
                                time: crate::app::components::format_message_time(row.created_at),
                                view,
                                highlights: SearchHighlights {
                                    active: if selected {
                                        hits.first().cloned()
                                    } else {
                                        None
                                    },
                                    matches: Rc::new(hits),
                                },
                            });
                        }
                        Preview::Messages(preview)
                    }
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_palette_filter(
        &mut self,
        change: HistoryFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.command_palette.history_query.with_filter(change);
        let input = &self.command_palette.search;
        input.update(cx, |input, cx| input.set_content(query, cx));
        window.focus(&input.read(cx).focus(), cx);
    }

    pub(super) fn cycle_palette_control(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let palette = &self.command_palette;
        if palette.view != CommandPaletteView::Search {
            self.move_command_palette_selection(if reverse { -1 } else { 1 }, cx);
            return;
        }
        let panel = &palette.panel;
        let search = palette.search.read(cx).focus();
        for menu in [&panel.project, &panel.date] {
            if menu.is_open() {
                menu.close(window, cx);
                window.focus(menu.trigger_focus_handle(), cx);
            }
        }
        let mut controls = vec![
            &search,
            panel.project.trigger_focus_handle(),
            panel.date.trigger_focus_handle(),
            &panel.saved,
        ];
        if !palette.retained_results && !palette.results.is_empty() {
            controls.push(&panel.open);
        }
        if matches!(panel.preview, Preview::Messages(_)) {
            controls.push(&panel.body);
        }
        let current = controls
            .iter()
            .position(|focus| focus.is_focused(window))
            .unwrap_or(0);
        let next = if reverse {
            current + controls.len() - 1
        } else {
            current + 1
        };
        window.focus(controls[next % controls.len()], cx);
    }

    pub(super) fn palette_filters(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let panel = &self.command_palette.panel;
        let query = &self.command_palette.history_query;
        let options = panel.project_options.clone();
        let project = query.project.clone();
        let date = query.date;
        let owner = cx.entity().downgrade();
        let project_owner = owner.clone();
        let project_trigger = chip(
            "search-project",
            "icons/ant/folder.svg",
            project
                .clone()
                .unwrap_or_else(|| tr!("session_search.project")),
            project.is_some(),
            theme,
        )
        .flex_1()
        .child(
            div()
                .ml_auto()
                .flex_none()
                .flex()
                .items_center()
                .child(icon(
                    "icons/ant/chevron-down.svg",
                    10.,
                    theme.text_secondary,
                )),
        );
        let project_menu = scrollable_dropdown_menu_with_priority(
            project_trigger,
            "search-project-menu",
            &panel.project,
            MenuAlign::BelowLeft,
            5,
            panel
                .project
                .trigger_bounds()
                .map_or(px(176.), |b| b.size.width),
            move |_| {
                let mut items = vec![filter_item(
                    tr!("sidebar.all_projects"),
                    HistoryFilter::Project(None),
                    project.is_none(),
                    &project_owner,
                )];
                for option in options.iter() {
                    let Some(name) = option else {
                        items.push(MenuItem::Separator);
                        continue;
                    };
                    let selected = project
                        .as_ref()
                        .is_some_and(|p| name.to_lowercase() == p.to_lowercase());
                    items.push(filter_item(
                        name.clone(),
                        HistoryFilter::Project(Some(name.clone())),
                        selected,
                        &project_owner,
                    ));
                }
                items
            },
        );
        let date_trigger = chip(
            "search-date",
            "icons/ant/calendar.svg",
            date.label(),
            date != HistoryDate::Any,
            theme,
        )
        .flex_none()
        .child(icon(
            "icons/ant/chevron-down.svg",
            10.,
            theme.text_secondary,
        ));
        let date_menu = dropdown_menu_with_priority(
            date_trigger,
            "search-date-menu",
            &panel.date,
            MenuAlign::BelowLeft,
            5,
            move |_| {
                HistoryDate::OPTIONS
                    .into_iter()
                    .map(|option| {
                        filter_item(
                            option.label(),
                            HistoryFilter::Date(option),
                            date == option,
                            &owner,
                        )
                    })
                    .collect()
            },
        );
        let saved = chip(
            "search-saved",
            if query.saved {
                "icons/ant/bookmark-filled.svg"
            } else {
                "icons/ant/bookmark.svg"
            },
            tr!("session_search.saved_short"),
            query.saved,
            theme,
        )
        .flex_none()
        .track_focus(&panel.saved)
        .tab_index(0)
        .tab_stop(true)
        .on_activation(cx, |this, window, cx| {
            this.apply_palette_filter(HistoryFilter::Saved, window, cx)
        });
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(FILTER_HEIGHT))
            .px(px(12.))
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .child(project_menu)
            .child(date_menu)
            .child(saved)
    }
}

fn chip(
    id: &'static str,
    asset: &'static str,
    label: String,
    active: bool,
    theme: Theme,
) -> Stateful<Div> {
    let color = if active {
        theme.accent
    } else {
        theme.text_secondary
    };
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .h(px(28.))
        .min_w_0()
        .px(px(7.))
        .flex()
        .items_center()
        .gap(px(4.))
        .rounded(px(7.))
        .border_1()
        .border_color(if active {
            theme.accent.opacity(0.35)
        } else {
            theme.border
        })
        .bg(if active {
            theme.accent.opacity(0.09)
        } else {
            theme.surface
        })
        .hover(|s| s.bg(theme.overlay_strong))
        .cursor_default()
        .focus_visible(|s| s.border_color(theme.accent))
        .text_color(color)
        .text_size(sp(12.))
        .font_weight(FontWeight::MEDIUM)
        .child(icon(asset, 13., color))
        .child(div().min_w_0().truncate().child(label))
}

fn filter_item(
    label: String,
    change: HistoryFilter,
    selected: bool,
    owner: &WeakEntity<Raku>,
) -> MenuItem {
    let owner = owner.clone();
    MenuItem::new(label, move |window, cx| {
        let _ = owner.update(cx, |this, cx| {
            this.apply_palette_filter(change.clone(), window, cx)
        });
    })
    .selected(selected)
}

impl Raku {
    fn copy_preview_selection(&self, cx: &mut Context<Self>) {
        if let Some(text) = self
            .command_palette
            .panel
            .selection
            .selection
            .borrow()
            .selected_text()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    pub(super) fn palette_preview(
        &self,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = &self.command_palette;
        let panel = &palette.panel;
        let pane = div().flex_1().min_w_0().h_full().flex().flex_col();
        let placeholder = |label: String| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .text_size(sp(14.))
                .text_color(theme.text_tertiary)
                .child(icon("icons/ant/search.svg", 24., theme.text_tertiary))
                .child(label)
        };
        let Some(item) = palette
            .results
            .get(palette.selected)
            .filter(|_| !palette.retained_results)
        else {
            return pane
                .child(placeholder(if palette.message_search_pending {
                    tr!("session_search.searching")
                } else {
                    tr!("session_search.preview")
                }))
                .into_any_element();
        };
        let session = matches!(item.action, PaletteAction::SelectTask(_));
        let open = chip(
            "search-open",
            "icons/ant/arrow-right.svg",
            if session {
                tr!("session_search.open")
            } else {
                tr!("session_search.run")
            },
            true,
            theme,
        )
        .flex_none()
        .track_focus(&panel.open)
        .tab_index(0)
        .tab_stop(true)
        .on_activation(cx, |this, window, cx| {
            this.execute_command_palette_selection(None, window, cx)
        });
        let title = div()
            .min_w_0()
            .truncate()
            .text_size(sp(15.))
            .text_color(theme.text)
            .child(palette_title_text(
                &item.label,
                &palette.history_query.text,
                true,
                window,
                theme,
            ));
        if !session {
            return pane
                .items_center()
                .justify_center()
                .gap(px(14.))
                .px(px(16.))
                .child(title)
                .child(open)
                .into_any_element();
        }
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(20.))
            .h(px(FILTER_HEIGHT))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(title)
                    .when_some(item.detail.clone(), |col, detail| {
                        col.child(
                            div()
                                .truncate()
                                .text_size(sp(12.))
                                .text_color(theme.text_tertiary)
                                .child(detail),
                        )
                    }),
            )
            .child(open);
        let pane = pane.child(header);
        let rows = match &panel.preview {
            Preview::Loading => {
                return pane
                    .child(placeholder(tr!("session_search.loading")))
                    .into_any_element();
            }
            Preview::Failed => {
                return pane
                    .child(placeholder(tr!("session_search.preview_failed")))
                    .into_any_element();
            }
            Preview::Empty => {
                return pane
                    .child(placeholder(tr!("session_search.preview_empty")))
                    .into_any_element();
            }
            Preview::Messages(rows) => rows,
        };
        if let Some(index) = panel.pending_reveal.take() {
            let generation = panel.generation;
            cx.on_next_frame(window, move |this, _, cx| {
                let panel = &this.command_palette.panel;
                if panel.generation == generation && panel.reveal(index) {
                    cx.notify();
                }
            });
        }
        let selection = panel.selection.clone();
        let selection_input = canvas(
            |_, _, _| (),
            move |_, _, window, _| md::render::install_selection_input(window, &selection),
        )
        .absolute()
        .size(px(0.));
        let mut body = div()
            .id("search-preview-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&panel.scroll)
            .track_focus(&panel.body)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.command_palette.panel.body, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &CopySelection, _, cx| this.copy_preview_selection(cx)),
            )
            .on_action(
                cx.listener(|this, _: &crate::input::Copy, _, cx| this.copy_preview_selection(cx)),
            )
            .tab_index(0)
            .tab_stop(true)
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|s| s.border_color(theme.accent))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let scroll = &this.command_palette.panel.scroll;
                let y = scroll.offset().y;
                let page = scroll.bounds().size.height * 0.9;
                let bottom = -scroll.max_offset().y;
                let next = match event.keystroke.key.as_str() {
                    "up" => y + px(40.),
                    "down" => y - px(40.),
                    "pageup" => y + page,
                    "pagedown" | "space" => y - page,
                    "home" => px(0.),
                    "end" => bottom,
                    "enter" => {
                        this.execute_command_palette_selection(None, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => return,
                };
                scroll.set_offset(gpui::point(px(0.), next.clamp(bottom, px(0.))));
                cx.notify();
                cx.stop_propagation();
            }));
        let colors = MarkdownPalette::from_theme(&theme);
        let metrics = self.transcript_markdown_metrics(MarkdownMetrics::BODY);
        for (index, row) in rows.iter().enumerate() {
            let (speaker, color) = match row.role {
                MessageRole::User => (tr!("command_palette.you"), theme.gauge),
                _ => (tr!("command_palette.agent"), theme.success),
            };
            let ctx = MarkdownCtx::new(
                format!("search-preview-{}", row.id),
                &colors,
                metrics,
                panel.selection.clone(),
            )
            .with_font_family(self.fonts.transcript.clone())
            .with_font_fallbacks(self.fonts.fallbacks())
            .with_streaming_animation(false)
            .with_math_enabled(false)
            // Browsing search hits must not fetch embedded images or open local files.
            // The Markdown renderer still shows the original alt text under this icon.
            .with_image_renderer(Rc::new(move |_, _, _| {
                icon("icons/ant/image.svg", 16., theme.text_tertiary).into_any_element()
            }))
            .with_search_highlights(row.highlights.clone());
            let target = item
                .content_match
                .as_ref()
                .is_some_and(|hit| hit.message_id == row.id);
            body = body.child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(22.))
                    .py(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .text_color(theme.text)
                    .when(index > 0, |row| row.border_t_1().border_color(theme.border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .text_size(sp(12.))
                            .text_color(theme.text_tertiary)
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(color)
                                    .child(speaker),
                            )
                            .child(row.time.clone())
                            .when(target, |line| {
                                line.child(icon(
                                    if palette.history_query.saved {
                                        "icons/ant/bookmark-filled.svg"
                                    } else {
                                        "icons/ant/search.svg"
                                    },
                                    13.,
                                    theme.text_secondary,
                                ))
                            }),
                    )
                    .children(md::render::markdown(&row.view, &ctx)),
            );
        }
        pane.child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(md::render::frame_reset(panel.selection.clone()))
                .child(body)
                .child(selection_input)
                .child(scrollbar::vertical(&panel.scroll, &panel.scrollbar)),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projectless_workspaces_appear_once_above_the_named_projects() {
        let root = Some(Path::new("/home/me/.raku/projects"));
        let projects = [
            Project::from_path("/home/me/.raku/projects/day/one".into()),
            Project::from_path("/home/me/.raku/projects/day/two".into()),
            Project::from_path("/work/raku".into()),
            Project::from_path("/work/articles".into()),
        ];
        let no_project = Some(tr!("project.no_project_name"));
        assert_eq!(
            project_filter_options(&projects, root),
            [
                no_project.clone(),
                None,
                Some("articles".into()),
                Some("raku".into())
            ]
        );
        assert_eq!(project_filter_options(&projects[..2], root), [no_project]);
        assert!(project_filter_options(&[], root).is_empty());
    }

    #[test]
    fn reveal_positions_the_hit_inside_an_offset_viewport_and_clamps_at_both_ends() {
        let rect =
            |top, height| Bounds::new(point(px(0.), px(top)), gpui::size(px(600.), px(height)));
        let viewport = rect(180., 500.);
        let reveal = |top, current| preview_offset(viewport, rect(top, 24.), px(current), px(800.));
        // A highlighted line clipped above the panel must move back into view.
        assert_eq!(reveal(120., -450.), px(-250.));
        assert_eq!(reveal(920., 0.), px(-600.));
        assert_eq!(reveal(204., 0.), px(0.));
        assert_eq!(reveal(1200., 0.), px(-800.));
    }

    #[test]
    fn preview_highlights_visible_markdown_and_excludes_follow_up_actions() {
        let message = SessionPreviewMessage {
            id: Uuid::new_v4(),
            role: MessageRole::Assistant,
            created_at: 0,
            text: "出现 **变化**，还有 Raku。\n\n```follow-up\n变化？\n- Yes\n- No\n```".into(),
        };
        let rows = prepare_rows(vec![message], "变化 raku");
        assert_eq!(rows[0].0.text, "出现 **变化**，还有 Raku。");
        let hits = &rows[0].1;
        assert_eq!(hits.len(), 2);
        let visible = "出现 变化，还有 Raku。";
        assert_eq!(&visible[hits[0].range.clone()], "变化");
        assert_eq!(&visible[hits[1].range.clone()], "Raku");
    }
}
