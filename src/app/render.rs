use super::run_progress::RunProgressPlace;
use super::*;

pub(super) fn should_render_empty_state(session: Option<&AgentSession>) -> bool {
    // Turns count as content even before any message exists: a
    // provider-initiated turn (Codex goal continuation) reasons for a while
    // before its first text delta, and the transcript's working indicator —
    // not the new-task greeting — is what represents that state.
    session
        .map(|session| {
            session.detail_loaded && session.messages.is_empty() && session.turns.is_empty()
        })
        .unwrap_or(true)
}

pub(super) fn panel_resize_handle<T: 'static>(
    id: &'static str,
    target: PanelResizeTarget,
    cx: &mut Context<T>,
    on_mouse_down: impl Fn(&mut T, &MouseDownEvent, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    // The right panel's left edge abuts the browser webview, a native view
    // that composites above every base-scene pixel at or beyond the edge.
    // Keep its resize hit area mostly left of the edge, where GPUI still
    // owns input; the other edges keep the conventional straddle.
    let (strip_left, strip_width) = match target {
        PanelResizeTarget::RightPanel => (-7.0, 8.0),
        PanelResizeTarget::Sidebar | PanelResizeTarget::FileTree => (-5.0, 10.0),
    };
    div()
        .id(id)
        .absolute()
        .top_0()
        .left(px(strip_left))
        .w(px(strip_width))
        .h_full()
        .cursor_col_resize()
        .on_mouse_down(MouseButton::Left, cx.listener(on_mouse_down))
}

impl Raku {
    pub(super) fn render_panel_resize_handle(
        &self,
        id: &'static str,
        target: PanelResizeTarget,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        panel_resize_handle(id, target, cx, move |this, event, window, cx| {
            this.begin_panel_resize(target, event, window, cx);
        })
    }
}

/// Panel geometry for the frame being built.
#[derive(Clone, Copy)]
struct PanelFrame {
    /// Width each panel lays its content out at, sliding or not.
    right_panel_content: f32,
    /// Width each panel occupies on screen: the eased slide while one runs.
    sidebar: f32,
    right_panel: f32,
    /// Which edge is mid-slide. The clip that keeps a sliding panel inside its
    /// narrowing container also cuts whatever that panel draws outside its own
    /// bounds — the right panel's resize handle sits entirely left of its edge
    /// — so each clip only goes on while its own panel is actually moving.
    right_panel_sliding: bool,
    /// An edge is still moving, so the frame loop has to keep going.
    sliding: bool,
}

/// Advance one panel's slide: the eased width while it runs, the settled
/// target once it is over. Retiring the tween here is what lets a closed
/// panel leave the element tree instead of lingering at zero width, still
/// rebuilding itself on every notify.
fn slide_width(slide: &mut Option<motion::WidthTween>, target: f32) -> f32 {
    match slide.and_then(|slide| slide.width_toward(target)) {
        Some(width) => width,
        None => {
            *slide = None;
            target
        }
    }
}

/// Projects slides off the left edge. Its list keeps the same layout width
/// until it is fully hidden. Sessions move with the visible edge.
#[derive(Default)]
pub(super) struct ProjectSlide {
    open: Option<bool>,
    tween: Option<motion::WidthTween>,
    content_width: f32,
    pub(super) width: f32,
}

impl ProjectSlide {
    pub(super) fn settle(&mut self, target: f32, animate: bool) {
        let open = target > 0.;
        let previous = self.open.replace(open);
        if !animate {
            self.tween = None;
        } else if previous.is_some_and(|was_open| was_open != open) {
            self.tween = Some(motion::WidthTween::new(self.width));
        }
        self.width = slide_width(&mut self.tween, target);
        if open || self.tween.is_none() {
            self.content_width = target;
        }
    }
}

impl Raku {
    /// An edge is currently animating. While this holds, the pane islands'
    /// root observer stops fanning root notifies out to every island (see
    /// [`RakuPane::bind`]) and lets the cached-view geometry checks decide
    /// which islands a slide tick actually rebuilds.
    pub(super) fn panels_sliding(&self) -> bool {
        self.right_panel_slide.is_some() || self.navigation.slide.tween.is_some()
    }

    /// Advance both slides once, before the cached panes read their widths.
    fn settle_panel_slides(&mut self, window: &Window, cx: &App) -> PanelFrame {
        let was_sliding = self.panels_sliding();
        let animate = !cx.reduce_motion();
        if !animate {
            self.right_panel_slide = None;
        }
        let projects = self.projects_target_width(window);
        self.navigation
            .slide
            .settle(projects, animate && self.panel_resize_drag.is_none());
        let (sidebar, right_panel_content) = self.effective_panel_widths(window);
        let right_panel = slide_width(
            &mut self.right_panel_slide,
            if self.right_panel_visible {
                right_panel_content
            } else {
                0.0
            },
        );
        self.sidebar_rendered_width = sidebar;
        self.right_panel_rendered_width = right_panel;
        let sliding = self.panels_sliding();
        if was_sliding && !sliding {
            // The observer gate held root-state fan-out away from any island
            // the slide left geometry-stable. One ungated notify now that
            // the slide is over rebuilds every island once, so whatever
            // root state changed during those 200ms lands the next frame.
            let root = window.current_view();
            window.on_next_frame(move |_, cx| cx.notify(root));
        }
        PanelFrame {
            right_panel_content,
            sidebar,
            right_panel,
            right_panel_sliding: self.right_panel_slide.is_some(),
            sliding,
        }
    }

    /// Width left for the chat column once the panels take theirs — the
    /// widths they are painted at this frame, so a transcript measured
    /// mid-slide matches the column it is laid out in.
    fn chat_viewport_width(&self, window: &Window) -> f32 {
        f32::from(window.viewport_size().width)
            - self.sidebar_rendered_width
            - self.right_panel_rendered_width
    }

    /// [`RakuPane`] delegate for the sidebar island.
    pub(super) fn sidebar_pane_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let projects = self.navigation.slide.width;
        let sessions = self.sidebar_rendered_width - projects;
        let rows = self.sidebar_rows_cached();
        div()
            .size_full()
            .flex()
            .when(projects > 0., |nav| {
                let list =
                    self.render_project_list(self.navigation.slide.content_width, window, cx);
                nav.child(
                    div()
                        .h_full()
                        .flex_none()
                        .w(px(projects))
                        .relative()
                        .when(self.navigation.slide.tween.is_some(), |clip| {
                            clip.overflow_hidden()
                        })
                        .child(list.absolute().top_0().right_0()),
                )
            })
            .child(self.render_sidebar(sessions, rows, window, cx))
            .into_any_element()
    }

    /// [`RakuPane`] delegate for the transcript island.
    pub(super) fn transcript_pane_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Each cached island owns its own image-cache epoch so replaying a
        // sibling from cache cannot unpin that sibling's visible images.
        if !self.panels_sliding() {
            self.remote_images
                .borrow_mut()
                .begin_frame(image_preview::ImageCacheSurface::Transcript);
        }
        let chat_viewport_width = self.chat_viewport_width(window);
        // The transcript's own element sizes itself with `flex_1`, which only
        // stretches inside a flex parent. A cached pane lays its content out
        // as a root, so give it that parent here or its height collapses to
        // the zero flex basis.
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(self.render_transcript(window, chat_viewport_width, cx))
            .into_any_element()
    }

    /// Measure live frame rate by counting renders over a sliding one-second
    /// window and keep requesting animation frames so the counter stays current.
    fn tick_fps(&mut self, window: &Window) {
        let now = Instant::now();
        self.fps_frame_count = self.fps_frame_count.saturating_add(1);
        if now.duration_since(self.fps_last_frame) >= Duration::from_secs(1) {
            self.fps_value = self.fps_frame_count as u32;
            self.fps_frame_count = 0;
            self.fps_last_frame = now;
        }
        window.request_animation_frame();
    }
}

/// Close menus a session switch left open, once this draw has finished. Their
/// toggle observers update the root entity, which stays leased for as long as
/// it renders, so closing them inline would panic — and abort the app, since
/// AppKit callbacks cannot unwind.
fn close_orphaned_menus(
    orphaned: &RefCell<Vec<ContextMenuHandle>>,
    window: &mut Window,
    cx: &mut App,
) {
    let menus = std::mem::take(&mut *orphaned.borrow_mut());
    if menus.is_empty() {
        return;
    }
    window.defer(cx, move |window, cx| {
        for menu in menus {
            menu.close(window, cx);
        }
    });
}

impl Render for Raku {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Panel geometry first: the browser sync right below reads whether a
        // panel is mid-slide, and settling here rather than at the point of
        // use keeps the pane islands and the transcript on one set of widths.
        close_orphaned_menus(&self.orphaned_menus, window, cx);
        let panels = self.settle_panel_slides(window, cx);
        let viewing_empty_global =
            self.viewing_empty_automations() || self.viewing_empty_favorites();
        let empty = viewing_empty_global || should_render_empty_state(self.selected_session());
        if panels.sliding {
            // The manual drive for the width tweens — the same scheduling
            // `with_animation` would do, minus its element-id keying.
            window.request_animation_frame();
        } else {
            let mut remote_images = self.remote_images.borrow_mut();
            remote_images.begin_frame(image_preview::ImageCacheSurface::Root);
            if empty {
                // No transcript pane is mounted; advance its epoch so images
                // from a previous session do not stay pinned indefinitely.
                remote_images.begin_frame(image_preview::ImageCacheSurface::Transcript);
            }
            if panels.right_panel <= 0.0 {
                // Right panel is hidden; advance its epoch so side-chat images
                // do not stay pinned while the panel is closed.
                remote_images.begin_frame(image_preview::ImageCacheSurface::RightPanel);
            }
        }
        // Settle native browser visibility before rendering the workspace
        // and its overlays.
        self.sync_native_views(cx);
        if self.fps_counter_visible {
            self.tick_fps(window);
        }
        let image_preview = self.render_image_preview(cx);
        let task_switcher = self.render_task_switcher(window, cx);
        // Keep running-turn elapsed labels current while the workspace is
        // visible; settled sessions leave the wake-up chain parked.
        self.schedule_time_label_wake(cx);
        self.sync_run_steps();

        let theme = Theme::current(cx);
        let permission = self.render_permission(cx);
        let command_palette = self.render_command_palette(window, cx);
        let commit_dialog = self.render_commit_dialog(cx);
        let goal_dialog = self.render_goal_dialog(window, cx);
        let automation_dialog = self.render_automation_dialog(window, cx);
        let group_dialog = self.render_group_dialog(window, cx);
        let toast = if self.settings_active {
            None
        } else {
            self.render_active_toast(cx)
        };
        div()
            .key_context("Raku")
            .on_action(cx.listener(Self::close_window_or_right_panel_tab_action))
            .on_action(cx.listener(Self::new_session_action))
            .on_action(cx.listener(Self::new_group_chat_action))
            .on_action(cx.listener(Self::new_project_action))
            // GPUI enables the File menu item when its action has a listener.
            // A blank New Task already has a session ID.
            .when(!empty, |root| {
                root.on_action(cx.listener(Self::export_conversation_action))
            })
            .on_action(cx.listener(Self::export_all_action))
            .on_action(cx.listener(Self::copy_conversation_action))
            .on_action(cx.listener(Self::copy_all_action))
            .on_action(cx.listener(Self::open_settings_action))
            .on_action(cx.listener(Self::toggle_projects_action))
            .on_action(cx.listener(Self::toggle_right_panel_action))
            .on_action(cx.listener(Self::toggle_side_chat_action))
            .on_action(cx.listener(Self::toggle_command_palette_action))
            .on_action(cx.listener(Self::toggle_quick_entry_action))
            .on_action(cx.listener(Self::open_resume_picker_action))
            .on_action(cx.listener(Self::toggle_fps_counter_action))
            .on_action(cx.listener(Self::navigate_back_action))
            .on_action(cx.listener(Self::navigate_forward_action))
            .on_action(cx.listener(Self::select_adjacent_sidebar_session_action))
            .on_action(cx.listener(Self::switch_task_forward_action))
            .on_action(cx.listener(Self::switch_task_backward_action))
            .on_action(cx.listener(Self::select_first_task_action))
            .on_action(cx.listener(Self::select_last_task_action))
            .on_action(cx.listener(Self::confirm_task_switch_action))
            .on_action(cx.listener(Self::cancel_task_switch_action))
            .on_action(cx.listener(Self::focus_composer_action))
            .on_action(cx.listener(Self::toggle_model_picker_action))
            .on_action(cx.listener(Self::toggle_usage_panel_action))
            .on_action(cx.listener(Self::save_right_panel_file_action))
            .on_action(cx.listener(Self::cancel_turn_action))
            .on_action(cx.listener(Self::copy_selection_action))
            .on_action(cx.listener(Self::copy_input_action))
            .on_action(cx.listener(Self::look_up_action))
            .on_action(cx.listener(Self::open_find_action))
            .on_action(cx.listener(Self::open_find_replace_action))
            .on_action(cx.listener(Self::close_find_action))
            .on_action(cx.listener(Self::find_next_action))
            .on_action(cx.listener(Self::find_previous_action))
            .on_action(cx.listener(Self::toggle_find_case_action))
            .on_action(cx.listener(Self::toggle_find_whole_word_action))
            .on_action(cx.listener(Self::toggle_find_regex_action))
            .on_action(cx.listener(Self::replace_all_matches_action))
            .on_modifiers_changed(cx.listener(Self::task_switcher_modifiers_changed))
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui::ModifiersChangedEvent, window, cx| {
                    this.sync_sidebar_remove_visibility(event.modifiers, window, cx);
                },
            ))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                this.sync_sidebar_remove_visibility(event.keystroke.modifiers, window, cx);
            }))
            .capture_any_mouse_down(cx.listener(Self::navigation_mouse_down))
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    this.sync_sidebar_remove_visibility(event.modifiers, window, cx);
                    this.resize_panel_mouse_move(event, window, cx);
                }),
            )
            .capture_any_mouse_up(cx.listener(Self::finish_panel_resize))
            .on_mouse_pressure(cx.listener(Self::mouse_pressure_look_up))
            .size_full()
            .relative()
            .flex()
            .text_color(theme.text)
            .font(self.fonts.interface_font())
            // The right panel slides through a
            // container that narrows while its content keeps its full width
            // and is clipped, so its surfaces never reflow on the way in or
            // out and their bounds stay put; only the clip moves.
            .when(panels.sidebar > 0.0, |root| {
                root.child(
                    div().h_full().flex_none().w(px(panels.sidebar)).child(
                        self.sidebar_pane.clone().cached(
                            StyleRefinement::default()
                                .w(px(panels.sidebar))
                                .h_full()
                                .flex_none(),
                        ),
                    ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .bg(theme.surface)
                    .when(panels.sidebar > 0.0, |element| {
                        element.border_l_1().border_color(theme.sidebar_border)
                    })
                    .child(self.render_header(cx))
                    .children(self.render_save_failure_banner(cx))
                    .child(if empty {
                        self.render_empty_state(cx)
                            .track_focus(&self.transcript_focus)
                            .into_any_element()
                    } else {
                        self.transcript_pane
                            .clone()
                            .cached(StyleRefinement::default().flex_1().min_h(px(0.0)).w_full())
                            .into_any_element()
                    })
                    // An empty task's page shows it itself.
                    .when(!empty, |element| {
                        element
                            .children(self.render_run_progress(RunProgressPlace::AboveComposer, cx))
                    })
                    .children(permission)
                    .when(
                        self.selected_project().is_some() && !viewing_empty_global,
                        |element| {
                            element
                                .children(self.render_queued_messages(cx))
                                .child(self.render_composer(window, cx))
                                .child(self.render_workspace_footer(cx))
                        },
                    )
                    .relative()
                    .children(toast)
                    .child(self.render_panel_resize_handle(
                        "sidebar-resize-handle",
                        PanelResizeTarget::Sidebar,
                        cx,
                    )),
            )
            .when(panels.right_panel > 0.0, |root| {
                root.child(
                    div()
                        .h_full()
                        .flex_none()
                        .w(px(panels.right_panel))
                        .flex()
                        .relative()
                        .when(panels.right_panel_sliding, |element| {
                            element.overflow_hidden()
                        })
                        // Pinned to the window's right edge, so the panel is
                        // uncovered from that edge inward rather than dragged
                        // across the screen.
                        .child(
                            self.right_panel.clone().cached(
                                StyleRefinement::default()
                                    .absolute()
                                    .top_0()
                                    .right_0()
                                    .w(px(panels.right_panel_content))
                                    .h_full(),
                            ),
                        ),
                )
            })
            .child(self.render_window_navigation(window, cx))
            .child(self.render_right_panel_navigation(cx))
            .children(command_palette)
            .children(commit_dialog)
            .children(goal_dialog)
            .children(automation_dialog)
            .children(group_dialog)
            .children(image_preview)
            .children(task_switcher)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_slide_only_on_visibility_changes_and_settle_without_motion() {
        let mut slide = ProjectSlide::default();
        slide.settle(180., true);
        assert!(slide.tween.is_none());
        assert_eq!(slide.width, 180.);
        slide.settle(150., true);
        assert!(slide.tween.is_none());
        assert_eq!(slide.width, 150.);

        slide.settle(0., true);
        assert!(slide.tween.is_some());
        assert_eq!(slide.content_width, 150.);
        assert!((0.0..=150.).contains(&slide.width));

        slide.settle(0., false);
        assert!(slide.tween.is_none());
        assert_eq!((slide.width, slide.content_width), (0., 0.));
        slide.settle(180., true);
        assert!(slide.tween.is_some());
        assert_eq!(slide.content_width, 180.);
        slide.settle(180., false);
        assert!(slide.tween.is_none());
        assert_eq!(slide.width, 180.);
    }

    struct OrphanedMenuHost {
        orphaned: RefCell<Vec<ContextMenuHandle>>,
        toggles: Vec<bool>,
    }

    impl Render for OrphanedMenuHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            close_orphaned_menus(&self.orphaned, window, cx);
            div()
        }
    }

    // Opening a task from a notification switches sessions with a picker still
    // open. Its observer updates the root, which is leased while it renders.
    #[gpui::test]
    fn orphaned_menu_observers_can_update_the_rendering_root(cx: &mut gpui::TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, _| OrphanedMenuHost {
            orphaned: RefCell::new(Vec::new()),
            toggles: Vec::new(),
        });
        let menu = cx.update(|window, cx| {
            let weak = host.downgrade();
            let menu = ContextMenuHandle::new(cx).on_toggle(move |open, _, cx| {
                weak.update(cx, |host, cx| {
                    host.toggles.push(open);
                    cx.notify();
                })
                .ok();
            });
            menu.open_context_menu(window, cx);
            menu
        });
        assert!(menu.is_open());

        host.update(cx, |host, cx| {
            host.orphaned.borrow_mut().push(menu.clone());
            cx.notify();
        });
        cx.run_until_parked();

        assert!(!menu.is_open());
        host.read_with(cx, |host, _| assert_eq!(host.toggles, [true, false]));
    }

    #[test]
    fn unloaded_history_never_renders_the_new_task_prompt() {
        let mut stored = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        stored.detail_loaded = false;

        assert!(!should_render_empty_state(Some(&stored)));

        let mut draft = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        assert!(should_render_empty_state(Some(&draft)));
        assert!(should_render_empty_state(None));

        draft.push_message(MessageRole::User, "Hello");
        assert!(!should_render_empty_state(Some(&draft)));
    }
}

impl Raku {
    /// Arm the dismiss timer and build the floating toast layer, if a toast
    /// is active. Every full-window surface (workspace and settings alike)
    /// must include this, or a toast raised there stays invisible until the
    /// user navigates away.
    pub(super) fn render_active_toast(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.start_toast_dismiss_timer(cx);
        let toast = self
            .toast
            .as_ref()
            .map(|toast| (toast.message.clone(), toast.tone, toast.id));
        toast.map(|(message, tone, generation)| {
            self.render_toast(message, tone, generation, cx)
                .into_any_element()
        })
    }

    fn render_toast(
        &self,
        message: String,
        tone: ToastTone,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current(cx);
        let status = match tone {
            ToastTone::Alert => Some(("icons/ant/alert-circle.svg", theme.danger)),
            ToastTone::Success => Some(("icons/ant/check-circle.svg", theme.success)),
            ToastTone::Info => None,
        };
        let palette = MarkdownPalette::from_theme(&theme);
        let metrics = self.chrome_markdown_metrics(MarkdownMetrics::BODY);
        let text_ctx = MarkdownCtx::new(
            format!("toast-{generation}"),
            &palette,
            metrics,
            self.toast_selection.clone(),
        )
        .with_font_family(self.fonts.interface.clone())
        .with_code_font_family(self.fonts.code.clone())
        .with_font_fallbacks(self.fonts.fallbacks());
        let message = md::render::plain_text(
            message,
            md::render::SANS_FAMILY,
            FontWeight::MEDIUM,
            theme.text,
            &text_ctx,
        );
        let dismiss = div()
            .id(SharedString::from(format!("dismiss-toast-{generation}")))
            .tab_index(0)
            .ml(px(8.0))
            .size(px(28.0))
            .flex_none()
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_ring(theme)
            .hover(|element| element.bg(theme.overlay))
            .active(|element| element.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tr!("common.dismiss_notification")))
            .child(icon("icons/x.svg", 15.0, theme.text_secondary))
            .on_click(cx.listener(|this, _, _, cx| {
                this.hide_toast();
                cx.notify();
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space" | "escape") {
                    this.hide_toast();
                    cx.notify();
                    cx.stop_propagation();
                }
            }));

        div()
            .id(SharedString::from(format!("toast-layer-{generation}")))
            .absolute()
            .left_0()
            .top(px(56.0))
            .w_full()
            .px(px(20.0))
            .flex()
            .justify_center()
            .child(
                div()
                    .id(SharedString::from(format!("toast-{generation}")))
                    .occlude()
                    .max_w(px(560.0))
                    .min_w_0()
                    .pl(px(15.0))
                    .pr(px(13.0))
                    .py(px(12.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(theme.border_strong.opacity(0.8))
                    .bg(theme.menu)
                    .shadow(vec![
                        gpui::BoxShadow::new(px(0.0), px(6.0), gpui::black().opacity(0.1))
                            .blur_radius(px(16.0)),
                    ])
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(sp(metrics.text_size))
                    .line_height(sp(metrics.line_height))
                    .text_color(theme.text)
                    .on_hover(cx.listener(|this, hovering: &bool, _, cx| {
                        this.set_toast_hovered(*hovering, cx);
                    }))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(md::render::frame_reset(self.toast_selection.clone()))
                    .when_some(status, |toast, (status_icon, status_color)| {
                        toast.child(icon(status_icon, 18.0, status_color))
                    })
                    .child(
                        div()
                            .flex_auto()
                            .min_w_0()
                            .whitespace_normal()
                            .child(message),
                    )
                    .child(dismiss)
                    .child(self.toast_selection_input()),
            )
            // Keep the toast top-centered just beneath Raku's 48px header.
            // GPUI's animation path honors the system reduce-motion preference
            // and resolves immediately.
            .with_animation(
                SharedString::from(format!("toast-enter-{generation}")),
                Animation::new(TOAST_ANIMATION_DURATION).with_easing(ease_out_quint()),
                |element, delta| {
                    element
                        .top(px(48.0 + 8.0 * delta))
                        .opacity(0.4 + 0.6 * delta)
                },
            )
    }
}
