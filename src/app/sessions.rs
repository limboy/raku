use super::*;

fn retain_runtime_after_cancel(provider: ProviderKind) -> bool {
    // Codex's app-server owns its provider process tree and resumes its native
    // session on the next prompt.
    provider != ProviderKind::Codex
}

fn new_task_runtime_mode(current: Option<&AgentSession>, remembered: RuntimeMode) -> RuntimeMode {
    current
        .map(|session| session.runtime_mode)
        .unwrap_or(remembered)
}

impl Raku {
    pub(crate) fn open_task_from_notification(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        self.select_session(session_id, cx);
    }

    pub(super) fn select_project(&mut self, project_id: Uuid, cx: &mut Context<Self>) {
        self.state.selected_project = Some(project_id);
        self.finished_project_ids.remove(&project_id);
        self.create_session_for(project_id, cx);
    }

    pub(super) fn select_session(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        self.finished_session_ids.remove(&session_id);
        self.request_session_activation(session_id, SessionActivationTransition::Visit, cx);
    }

    pub(crate) fn select_message(
        &mut self,
        session_id: Uuid,
        message_id: Uuid,
        query: String,
        cx: &mut Context<Self>,
    ) {
        if !self
            .state
            .sessions
            .iter()
            .any(|s| s.id == session_id && s.is_listed_task())
        {
            self.show_toast(tr!("errors.export_session_missing"));
            return;
        }
        self.settings_page = None;
        self.request_session_activation(
            session_id,
            SessionActivationTransition::Message { message_id, query },
            cx,
        );
    }

    fn request_session_activation(
        &mut self,
        session_id: Uuid,
        transition: SessionActivationTransition,
        cx: &mut Context<Self>,
    ) {
        if !self
            .state
            .sessions
            .iter()
            .any(|session| session.id == session_id)
        {
            return;
        }
        self.finished_session_ids.remove(&session_id);
        self.reveal_sidebar_session(session_id);
        let needs_hydration = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| !session.detail_loaded);
        if needs_hydration {
            self.pending_session_activation = Some(PendingSessionActivation {
                session_id,
                transition,
            });
            // Keep the current transcript visible until the daemon returns the
            // target session, but acknowledge the click immediately in the
            // sidebar instead of making the UI appear unresponsive.
            cx.notify();
            self.ensure_session_loaded(session_id, cx);
            return;
        }
        self.pending_session_activation = None;
        self.finish_session_activation(session_id, transition, cx);
    }

    fn finish_session_activation(
        &mut self,
        session_id: Uuid,
        transition: SessionActivationTransition,
        cx: &mut Context<Self>,
    ) {
        match transition {
            SessionActivationTransition::Message { message_id, query } => {
                self.session_navigation
                    .visit(self.state.selected_session, session_id);
                self.activate_session(session_id, cx);
                self.reveal_history_message(message_id, query, cx);
                return;
            }
            SessionActivationTransition::Visit => self
                .session_navigation
                .visit(self.state.selected_session, session_id),
            SessionActivationTransition::Back { from } => {
                if self.state.selected_session != Some(from)
                    || self.session_navigation.back_target() != Some(session_id)
                {
                    return;
                }
                let _ = self.session_navigation.go_back(from);
            }
            SessionActivationTransition::Forward { from } => {
                if self.state.selected_session != Some(from)
                    || self.session_navigation.forward_target() != Some(session_id)
                {
                    return;
                }
                let _ = self.session_navigation.go_forward(from);
            }
        }
        self.activate_session(session_id, cx);
    }

    /// Loads a session's transcript if startup only fetched its list columns.
    ///
    /// The SQLite query and daemon round trip both stay off the UI thread. The
    /// current selection stays rendered until the requested session is whole.
    pub(super) fn ensure_session_loaded(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let needs_hydration = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| !session.detail_loaded);
        if !needs_hydration || !self.session_hydrations.insert(session_id) {
            return;
        }
        let daemon = self.daemon.clone();
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match raku_client::persistence::hydrate_session_with_revision(
                        &daemon, session_id,
                    )? {
                        Some(hydrated) => {
                            let baseline = hydrated.sync_revision.map(|revision| {
                                raku_client::persistence::SessionSyncBaseline::from_session(
                                    &hydrated.session,
                                    revision,
                                )
                            });
                            Ok((hydrated.session, baseline))
                        }
                        None => {
                            anyhow::bail!("the task no longer exists")
                        }
                    }
                })
                .await;
            let _ = raku.update(cx, |raku, cx| {
                raku.session_hydrations.remove(&session_id);
                match result {
                    Ok((session, baseline)) => {
                        let replaced = if let Some(existing) = raku
                            .state
                            .sessions
                            .iter_mut()
                            .find(|existing| existing.id == session_id)
                        {
                            // An automation delivery may have loaded it while this
                            // fetch was in flight; its copy predates that
                            // update and would drop it.
                            if !existing.detail_loaded {
                                *existing = session;
                                if let Some(baseline) = baseline {
                                    raku.store.record_session_baseline(baseline);
                                }
                            }
                            true
                        } else {
                            false
                        };
                        let pending = raku
                            .pending_session_activation
                            .take_if(|pending| pending.session_id == session_id);
                        if replaced && let Some(pending) = pending {
                            raku.finish_session_activation(session_id, pending.transition, cx);
                        } else if raku.state.selected_session == Some(session_id) {
                            raku.reset_visible_state();
                            raku.reset_transcript_rows(raku.transcript_row_count());
                            raku.refresh_composer_sources(cx);
                        }
                        // A group round may be waiting on this member.
                        if raku.group_chat.has_work() {
                            raku.reconcile_group_rounds(cx);
                        }
                    }
                    Err(error) => {
                        raku.group_member_load_failed(session_id, cx);
                        if raku
                            .pending_session_activation
                            .as_ref()
                            .is_some_and(|pending| pending.session_id == session_id)
                        {
                            raku.pending_session_activation = None;
                        }
                        raku.show_toast(tr!("errors.open_session", error = error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn activate_session(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        self.finished_session_ids.remove(&session_id);
        let session_changed = self.state.selected_session != Some(session_id);
        if session_changed {
            self.remember_transcript_position();
            self.capture_and_save_current_composer_draft(cx);
            self.store_selected_right_panel_state(cx);
        }
        self.state.selected_session = Some(session_id);
        self.task_switcher.record_access(session_id);
        if let Some((project_id, runtime_mode, is_automation)) = self
            .selected_session()
            .map(|session| (session.project_id, session.runtime_mode, session.is_automation()))
        {
            self.state.selected_project = Some(project_id);
            self.finished_project_ids.remove(&project_id);
            if is_automation {
                self.navigation.global = Some(SidebarProjectFilter::Automations);
            } else {
                if self.navigation.global == Some(SidebarProjectFilter::Automations) {
                    self.navigation.global = None;
                }
                self.state.last_runtime_mode = runtime_mode;
            }
        }
        // Activation may have switched projects after the initial request's
        // reveal, so sync the filtered history before revealing its selection.
        self.reveal_sidebar_session(session_id);
        if self
            .selected_session()
            .is_some_and(|session| !session.has_started())
        {
            self.session_navigation.remember_new_task(session_id);
        }
        if session_changed {
            self.restore_selected_composer_draft(cx);
            self.sync_user_input_answer(cx);
            self.restore_right_panel_state(session_id, cx);
        } else {
            self.ensure_right_panel_terminals(cx);
        }
        self.reset_visible_state();
        if session_changed {
            // Each materialized worktree has its own cache entry. A task that
            // finished while another session was selected could otherwise
            // retain the clean snapshot captured before its agent made edits.
            self.refresh_selected_branch_snapshot(cx);
        }
        self.refresh_composer_sources(cx);
        self.reset_transcript_rows(self.transcript_row_count());
        self.restore_transcript_position(session_id);
        self.save();
        self.maybe_refresh_plan_usage(cx);
        if self
            .selected_session()
            .is_some_and(AgentSession::has_started)
        {
            self.start_runtime_attachment(session_id, cx);
        }
        cx.notify();
    }

    /// Drops cached answers about the workspace on disk.
    ///
    /// These queries cache to keep `git` and directory walks out of frames, but
    /// nothing tells us when the working tree changes underneath. Rather than
    /// expire on a timer, they are dropped at the moments the answer plausibly
    /// moved — coming back to the window, or a turn finishing.
    pub(super) fn invalidate_workspace_queries(&mut self, cx: &mut Context<Self>) {
        let Some(workspace_path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            return;
        };
        self.branch_snapshots.invalidate(&workspace_path);
        self.refresh_workspace_surfaces(cx);
        self.invalidate_composer_sources(cx);
    }

    pub(super) fn create_session_for(&mut self, project_id: Uuid, cx: &mut Context<Self>) {
        if let Some(draft_id) = self
            .state
            .sessions
            .iter()
            .find(|session| session.project_id == project_id && session.is_task_draft())
            .map(|session| session.id)
        {
            self.state.refresh_new_session_model_selection(draft_id);
            self.select_session(draft_id, cx);
            return;
        }
        // A task opened from the current task carries its working access mode.
        // `last_runtime_mode` covers launch and the few creation paths without
        // a selected source task.
        let runtime_mode =
            new_task_runtime_mode(self.selected_session(), self.state.last_runtime_mode);
        let mut session = self.state.new_session(project_id);
        session.runtime_mode = runtime_mode;
        let id = session.id;
        self.state.push_session(session);
        self.select_session(id, cx);
    }

    pub(super) fn remove_session(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if self.response_fork_preparations.contains_key(&session_id) {
            self.show_toast(tr!("session.response_fork_in_progress"));
            cx.notify();
            return;
        }
        if self
            .state
            .sessions
            .iter()
            .any(|session| session.id == session_id && session.is_child())
        {
            self.remove_side_chat(session_id, cx);
            return;
        }
        // Side chats and subagents branch off this task and go with it.
        for subagent_id in self.subagent_ids_for(session_id) {
            self.remove_side_chat(subagent_id, cx);
        }
        for side_chat_id in self.side_chat_ids_for(session_id) {
            self.remove_side_chat(side_chat_id, cx);
        }
        for member_id in self.group_member_ids_for(session_id) {
            self.remove_side_chat(member_id, cx);
        }
        self.forget_group(session_id);
        self.finished_session_ids.remove(&session_id);
        self.cancel_automation_run(session_id);
        if self
            .automation_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.editing_session() == Some(session_id))
        {
            self.automation_dialog = None;
        }
        self.forget_context_snapshot(session_id, cx);
        let Some(index) = self
            .state
            .sessions
            .iter()
            .position(|session| session.id == session_id)
        else {
            return;
        };
        let project_id = self.state.sessions[index].project_id;
        let was_automation = self.state.sessions[index].is_automation();
        let composer_draft_key =
            crate::persistence::ComposerDraftKey::for_session(&self.state.sessions[index]);
        let projectless = self
            .state
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .is_some_and(Project::is_projectless);
        let project_path = self
            .workspace_path_for_session(&self.state.sessions[index])
            .map(std::path::Path::to_path_buf);
        let was_selected = self.state.selected_session == Some(session_id);
        self.cancel_host_tools_for_surface_session(
            session_id,
            host_tools::CancelDisposition::SuppressReply,
        );
        self.host_tools
            .allowed_origins
            .retain(|(caller, _)| *caller != session_id);
        self.submission_preparations.remove(&session_id);
        self.goal_runtime_starts.remove(&session_id);
        self.pending_goal_operations.remove(&session_id);
        self.goal_observed_at.remove(&session_id);
        self.reset_session_runtime(session_id);
        self.background_work.remove(&session_id);
        self.task_lists.remove(&session_id);
        self.remove_right_panel_session_state(session_id, cx);
        self.remove_composer_draft(composer_draft_key, cx);
        self.navigation.positions.remove(&session_id);
        self.state.sessions.remove(index);
        self.state.pinned_session_ids.remove(&session_id);
        self.state
            .message_bookmarks
            .retain(|_, owner| *owner != session_id);
        if let Err(error) = self.store.remove_session(session_id) {
            self.show_toast(tr!("errors.save_local_state", error = error));
        }
        if self
            .pending_session_activation
            .as_ref()
            .is_some_and(|pending| pending.session_id == session_id)
        {
            self.pending_session_activation = None;
        }
        self.session_navigation.remove(session_id);
        self.task_switcher.remove(session_id);
        let project_still_used = self
            .state
            .sessions
            .iter()
            .any(|session| session.project_id == project_id);
        if projectless && !project_still_used {
            self.remove_composer_draft(
                crate::persistence::ComposerDraftKey::NewSession(project_id),
                cx,
            );
            self.state
                .projects
                .retain(|project| project.id != project_id);
            if self.state.selected_project == Some(project_id) {
                self.state.selected_project = None;
            }
        }
        if let Some(project_path) = project_path {
            let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
            cx.background_executor()
                .spawn(async move {
                    let _ = workspace.request(raku_client::WorkspaceOperation::DeleteSessionRefs {
                        cwd: project_path,
                        session_id,
                    });
                })
                .detach();
        }
        self.invalidate_checkpoint_refs();

        if was_selected {
            self.state.selected_session = None;
            if was_automation {
                self.navigation.global = Some(SidebarProjectFilter::Automations);
                let next_automation = self
                    .state
                    .sessions
                    .iter()
                    .filter(|session| session.is_automation() && !session.is_child())
                    .max_by_key(|session| session.updated_at)
                    .map(|session| session.id);
                if let Some(session_id) = next_automation {
                    self.select_session(session_id, cx);
                } else {
                    self.state.selected_project = None;
                    self.reset_visible_state();
                    self.save();
                    cx.notify();
                }
            } else {
                let next_session = self
                    .state
                    .sessions
                    .iter()
                    .filter(|session| {
                        session.project_id == project_id
                            && !session.is_automation()
                            && !session.is_child()
                    })
                    .max_by_key(|session| session.updated_at)
                    .map(|session| session.id);
                if let Some(session_id) = next_session {
                    self.select_session(session_id, cx);
                } else if projectless {
                    self.create_projectless_session(cx);
                } else {
                    self.create_session_for(project_id, cx);
                }
            }
        } else {
            self.save();
            cx.notify();
        }

        // Only now is the row gone, so the sweep can see which blobs are
        // genuinely unreferenced. It reads the database and walks the blob
        // directory, so it stays off the UI thread.
        let sweep = self.store.blob_sweep();
        cx.background_executor()
            .spawn(async move { sweep() })
            .detach();
    }

    pub(super) fn new_session_action(
        &mut self,
        _: &NewSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_page = None;
        if self.sidebar_project_filter() == SidebarProjectFilter::Automations {
            self.open_new_automation_dialog(window, cx);
            return;
        }
        let current_project = self
            .selected_project()
            .map(|project| (project.id, project.is_projectless()));
        match current_project {
            Some((_, true)) => self.create_projectless_session(cx),
            Some((project_id, false)) => {
                if let Some(session_id) = self
                    .session_navigation
                    .remembered_new_task(&self.state.sessions, project_id)
                {
                    self.state.refresh_new_session_model_selection(session_id);
                    self.select_session(session_id, cx);
                } else {
                    self.create_session_for(project_id, cx);
                }
            }
            None => self.create_projectless_session(cx),
        }
        let focus_handle = self.composer_focus(cx);
        window.focus(&focus_handle, cx);
    }

    pub(super) fn new_project_action(
        &mut self,
        _: &NewProject,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_project(cx);
    }

    /// Dismisses any floating overlay that paints above the settings popup
    /// (task switcher, image preview, modal dialogs, command palette, and
    /// open menus). Returns `true` when a modal dialog or menu was dismissed
    /// so callers do not capture its soon-detached focus handle.
    pub(super) fn dismiss_overlays_above_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let had_dialog = self.automation_dialog.is_some()
            || self.commit_dialog.is_some()
            || self.goal_dialog.is_some()
            || self.goal_dialog_request.is_some()
            || self.group_chat.dialog.is_some();

        self.cancel_task_switcher(window, cx);
        self.close_image_preview(window, cx);
        self.close_command_palette(window, cx);
        self.close_automation_dialog(window, cx);
        self.close_commit_dialog(window, cx);
        self.close_goal_dialog(window, cx);
        self.close_group_dialog(window, cx);

        let menus = self
            .menus
            .borrow()
            .values()
            .filter(|menu| menu.is_open())
            .cloned()
            .collect::<Vec<_>>();
        let had_menus = !menus.is_empty();
        if had_menus {
            window.defer(cx, move |window, cx| {
                for menu in menus {
                    menu.close(window, cx);
                }
            });
        }
        had_dialog || had_menus
    }

    /// Dismisses settings and any other floating overlays before mounting a
    /// workspace modal dialog so modals never stack over Settings or each
    /// other.
    pub(super) fn dismiss_overlays_for_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_settings_popup(window, cx);
        self.dismiss_overlays_above_settings(window, cx);
    }

    pub(super) fn open_settings_action(
        &mut self,
        _: &OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Settings paints below modal dialogs, command palette, image
        // preview, and the task switcher; dismiss any of those first so
        // ⌘, always brings Settings to the front cleanly.
        let dismissed_transient = self.dismiss_overlays_above_settings(window, cx);
        if let Some(page) = self.settings_page {
            window.focus(&self.settings_tab_focus[page as usize], cx);
            cx.notify();
            return;
        }
        self.settings_previous_focus = if dismissed_transient {
            Some(self.composer_focus(cx))
        } else {
            window.focused(cx)
        };
        self.open_settings_page(SettingsPage::Appearance, cx);
        self.settings_focus_generation = self.settings_focus_generation.wrapping_add(1);
        let generation = self.settings_focus_generation;
        let entity = cx.entity().downgrade();
        // Coalesce mounting and focus into the first draw, rather than
        // refreshing the whole window again after an unfocused frame.
        // Focus the popup itself, not its first tab: opening from ⌘, counts
        // as keyboard input, so a focused tab would draw its focus ring
        // until the mouse moved. Tab still steps into the sidebar from here.
        window.defer(cx, move |window, cx| {
            let _ = entity.update(cx, |this, cx| {
                if this.settings_focus_generation == generation && this.settings_page.is_some() {
                    window.focus(&this.settings_focus, cx);
                }
            });
        });
        cx.notify();
    }

    pub(super) fn toggle_right_panel_action(
        &mut self,
        _: &ToggleRightPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.right_panel_visible {
            if self.right_panel.read(cx).contains_focused(window, cx) {
                window.focus(&self.right_panel_toggle_focus, cx);
            }
            self.right_panel
                .update(cx, |panel, cx| panel.close_open_menus(window, cx));
            self.set_right_panel_visible(false, cx);
        } else {
            self.set_right_panel_visible(true, cx);
        }
    }

    pub(super) fn toggle_fps_counter_action(
        &mut self,
        _: &ToggleFpsCounter,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fps_counter_visible = !self.fps_counter_visible;
        cx.notify();
    }

    /// A toggle's slide, starting from the width the panel currently occupies
    /// so an interrupted one reverses from where its edge actually is.
    /// Reduce-motion gets `None`: the panel simply appears at its new width,
    /// and no frames are scheduled for it.
    fn begin_panel_slide(&self, from: f32, cx: &App) -> Option<motion::WidthTween> {
        (!cx.reduce_motion()).then(|| motion::WidthTween::new(from))
    }

    pub(super) fn set_right_panel_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if visible {
            self.right_panel.update(cx, |panel, cx| {
                panel.request_active_terminal_focus();
                cx.notify();
            });
        } else {
            let orphaned = self.right_panel.update(cx, |panel, _| {
                panel.clear_pending_focus();
                panel.take_open_menus()
            });
            self.orphaned_menus.borrow_mut().extend(orphaned);
        }
        if self.right_panel_visible == visible {
            return;
        }
        self.navigation.show_during_review = false;
        self.right_panel_visible = visible;
        self.right_panel_slide = self.begin_panel_slide(self.right_panel_rendered_width, cx);
        self.persist_panel_layout();
        cx.notify();
    }

    pub(super) fn persist_panel_layout(&mut self) {
        self.state.right_panel_visible = self.right_panel_visible;
        self.state.sidebar_width = self.sidebar_width;
        self.state.right_panel_width = self.right_panel_width;
        self.save();
    }

    /// Mirror the live window frame into persisted state; disk waits for the
    /// app-quit save (any other `save` carries the frame along for free).
    /// macOS reports a zoomed window as `Windowed` with screen-filling bounds,
    /// so while maximized (and while fullscreen) the last floating frame is
    /// kept as the restore size — and the display it was captured on — and
    /// only the flag advances.
    pub(super) fn capture_window_state(&mut self, window: &Window, cx: &App) {
        // Bounds also change when the OS relocates the window — a monitor
        // unplugged, a display asleep. Those moves are not the user's; like
        // Zed, only capture while the window is the active one.
        if !window.is_window_active() {
            return;
        }
        let previous = self.state.window_state;
        let screen = window.display(cx);
        let display = screen.as_ref().and_then(|display| display.uuid().ok());
        // A zoom animates, and every step reports a `Windowed` frame that is
        // not yet exactly the visible area. Recording those as the floating
        // frame would reopen the window nearly full-size, where AppKit's
        // `zoom:` reads it as already zoomed and shrinks it instead — leaving
        // a gap at the right and bottom. A frame that nearly fills the display
        // is treated as maximized and leaves the floating frame alone.
        let fills_display = |bounds: Bounds<Pixels>| {
            window.is_maximized()
                || screen
                    .as_ref()
                    .is_some_and(|screen| nearly_fills(bounds.size, screen.visible_bounds().size))
        };
        self.state.window_state = Some(match window.window_bounds() {
            WindowBounds::Fullscreen(restore) => {
                previous.unwrap_or_else(|| persisted_window_state(restore, false, display))
            }
            WindowBounds::Maximized(restore) => persisted_window_state(restore, true, display),
            WindowBounds::Windowed(bounds) if fills_display(bounds) => PersistedWindowState {
                maximized: true,
                ..previous.unwrap_or_else(|| persisted_window_state(bounds, true, display))
            },
            WindowBounds::Windowed(bounds) => persisted_window_state(bounds, false, display),
        });
    }

    /// The combined navigation width follows the visible project edge.
    /// The right panel keeps its layout width while its container slides.
    pub(super) fn effective_panel_widths(&self, window: &Window) -> (f32, f32) {
        let projects = self.navigation.slide.width;
        let (sessions, right) = fitted_panel_widths(
            f32::from(window.viewport_size().width) - projects,
            true,
            self.right_panel_visible || self.right_panel_slide.is_some(),
            self.sidebar_width,
            self.right_panel_width,
        );
        (projects + sessions, right)
    }

    pub(super) fn begin_panel_resize(
        &mut self,
        target: PanelResizeTarget,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_panel_resize_at(target, f32::from(event.position.x), window, cx);
        cx.stop_propagation();
    }

    pub(super) fn begin_panel_resize_at(
        &mut self,
        target: PanelResizeTarget,
        start_mouse_x: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let projects = self.projects_target_width(window);
        self.navigation.slide.settle(projects, false);
        let (sidebar_width, right_panel_width) = self.effective_panel_widths(window);
        // A drag tracks the pointer directly; whatever slide was still
        // finishing would fight it for the same edge.
        let start_width = match target {
            PanelResizeTarget::Sidebar => {
                self.sidebar_width = sidebar_width - self.navigation.slide.width;
                self.sidebar_width
            }
            PanelResizeTarget::RightPanel => {
                self.right_panel_slide = None;
                self.right_panel_width = right_panel_width;
                right_panel_width
            }
            PanelResizeTarget::FileTree => {
                let width = fitted_file_tree_width(
                    right_panel_width,
                    self.right_panel.read(cx).file_tree_width(),
                );
                self.right_panel.update(cx, |panel, cx| {
                    panel.set_file_tree_width(width);
                    cx.notify();
                });
                width
            }
        };
        self.panel_resize_drag = Some(PanelResizeDrag {
            target,
            start_mouse_x,
            start_width,
        });
        if target != PanelResizeTarget::FileTree {
            cx.notify();
        }
    }

    pub(super) fn resize_panel_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.panel_resize_drag else {
            return;
        };
        let viewport_width = f32::from(window.viewport_size().width);
        let (sidebar_width, right_panel_width) = self.effective_panel_widths(window);
        let delta = f32::from(event.position.x) - drag.start_mouse_x;
        match drag.target {
            PanelResizeTarget::Sidebar => {
                let maximum = SIDEBAR_MAX_WIDTH
                    .min(
                        viewport_width
                            - self.navigation.slide.width
                            - MAIN_PANEL_MIN_WIDTH
                            - right_panel_width,
                    )
                    .max(SIDEBAR_MIN_WIDTH);
                let width = (drag.start_width + delta).clamp(SIDEBAR_MIN_WIDTH, maximum);
                if (self.sidebar_width - width).abs() < 0.5 {
                    return;
                }
                self.sidebar_width = width;
            }
            PanelResizeTarget::RightPanel => {
                let maximum = RIGHT_PANEL_MAX_WIDTH
                    .min(viewport_width - MAIN_PANEL_MIN_WIDTH - sidebar_width)
                    .max(RIGHT_PANEL_MIN_WIDTH);
                let width = (drag.start_width - delta).clamp(RIGHT_PANEL_MIN_WIDTH, maximum);
                if (self.right_panel_width - width).abs() < 0.5 {
                    return;
                }
                self.right_panel_width = width;
            }
            PanelResizeTarget::FileTree => {
                let maximum = FILE_TREE_MAX_WIDTH
                    .min(right_panel_width - FILE_EDITOR_MIN_WIDTH)
                    .max(FILE_TREE_MIN_WIDTH);
                let width = (drag.start_width - delta).clamp(FILE_TREE_MIN_WIDTH, maximum);
                let current = self.right_panel.read(cx).file_tree_width();
                if (current - width).abs() < 0.5 {
                    return;
                }
                self.right_panel.update(cx, |panel, cx| {
                    panel.set_file_tree_width(width);
                    cx.notify();
                });
                return;
            }
        }
        cx.notify();
    }

    pub(super) fn finish_panel_resize(
        &mut self,
        event: &MouseUpEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left
            && let Some(drag) = self.panel_resize_drag.take()
        {
            if drag.target != PanelResizeTarget::FileTree {
                self.persist_panel_layout();
                cx.notify();
            }
        }
    }

    pub(super) fn navigate_back_action(
        &mut self,
        _: &NavigateBack,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.is_some() {
            self.close_settings_popup(window, cx);
            return;
        }

        let Some(current) = self.state.selected_session else {
            return;
        };
        if let Some(target) = self.session_navigation.back_target() {
            self.settings_page = None;
            self.request_session_activation(
                target,
                SessionActivationTransition::Back { from: current },
                cx,
            );
        }
    }

    pub(super) fn navigate_forward_action(
        &mut self,
        _: &NavigateForward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.is_some() {
            return;
        }

        let Some(current) = self.state.selected_session else {
            return;
        };
        if let Some(target) = self.session_navigation.forward_target() {
            self.settings_page = None;
            self.request_session_activation(
                target,
                SessionActivationTransition::Forward { from: current },
                cx,
            );
        }
    }

    pub(super) fn navigation_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_sidebar_remove_visibility(event.modifiers, window, cx);
        match event.button {
            MouseButton::Navigate(NavigationDirection::Back) => {
                cx.stop_propagation();
                self.navigate_back_action(&NavigateBack, window, cx);
            }
            MouseButton::Navigate(NavigationDirection::Forward) => {
                cx.stop_propagation();
                self.navigate_forward_action(&NavigateForward, window, cx);
            }
            _ => {}
        }
    }

    pub(super) fn focus_composer_action(
        &mut self,
        _: &FocusComposer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_page = None;
        let focus_handle = self.composer_focus(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    pub(super) fn cancel_turn_action(
        &mut self,
        _: &CancelTurn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The switcher focus lands after its deferred overlay is painted.
        // Route the root Escape action here too so an immediate press always
        // cancels the provisional selection instead of reaching the session.
        if self.task_switcher.is_open() {
            self.cancel_task_switcher(window, cx);
            return;
        }
        if self.settings_page.is_some() {
            self.close_settings_popup(window, cx);
            return;
        }
        if self.message_edit.is_some() {
            self.cancel_message_edit(window, cx);
            return;
        }
        // Escape in a side chat's composer leaves the side chat; it must
        // never arm a stop of the main task's turn.
        if self.side_chat.composer.read(cx).focus().is_focused(window) {
            let focus = self.composer_focus(cx);
            window.focus(&focus, cx);
            return;
        }
        // Escape first backs out of a staged group reply, the newest
        // transient state on screen, so it never arms a stop the user did
        // not mean.
        if self.cancel_selected_group_reply(window, cx) {
            return;
        }
        // Dismiss the history highlight before Escape can arm a turn stop.
        if self.message_reveal.take().is_some() {
            cx.notify();
            return;
        }
        let Some(target) = self.selected_escape_stop_target() else {
            self.cancel_turn(cx);
            return;
        };
        match self.escape_stop_confirmation.press(target, Instant::now()) {
            EscapeStopPress::Stop => self.cancel_turn(cx),
            EscapeStopPress::Arm(arm) => {
                cx.notify();
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(ESCAPE_STOP_CONFIRMATION_TIMEOUT)
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.escape_stop_confirmation.expire(arm) {
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
    }

    fn selected_escape_stop_target(&self) -> Option<EscapeStopTarget> {
        let session = self.selected_session()?;
        (!self.submission_preparations.contains(&session.id) && session.is_busy())
            .then(|| EscapeStopTarget::for_session(session))
    }

    pub(super) fn reset_visible_state(&mut self) {
        self.activities_expanded.clear();
        self.expanded_activity_items.clear();
        self.expanded_turns.clear();
        self.expanded_changed_files.clear();
        self.code_reviews.get_mut().clear();
        self.transcript_control_focuses.borrow_mut().clear();
        self.user_message_viewports.borrow_mut().clear();
        self.hovered_response_row = None;
        // Selection belongs to the session being left.
        self.transcript_selection.selection.borrow_mut().clear();
        self.transcript_selection.registry.borrow_mut().clear();
        self.reset_transcript_search_for_session();
        let (streaming_messages, live_reasoning) = self.selected_session().map_or_else(
            || (Vec::new(), Vec::new()),
            |session| {
                let messages = session
                    .messages
                    .iter()
                    .filter(|message| message.role == MessageRole::Assistant && message.streaming)
                    .map(|message| message.id)
                    .collect();
                let reasoning = session
                    .transcript_blocks
                    .iter()
                    .flat_map(|block| &block.activities)
                    .filter(|activity| activity.reasoning.is_some() && !activity.complete)
                    .map(|activity| activity.id)
                    .collect();
                (messages, reasoning)
            },
        );
        // Parsed messages are keyed by message id, which is unique across
        // sessions, so they stay cached — switching back to a recent session
        // then costs no re-parse. Bounded so a long-running window cannot grow
        // without limit.
        let mut message_markdown = self.message_markdown.borrow_mut();
        let cached_bytes: usize = message_markdown
            .values()
            .map(md::render::MarkdownView::source_len)
            .sum();
        if cached_bytes > MAX_CACHED_MESSAGE_SOURCE_BYTES {
            message_markdown.clear();
        }
        for id in streaming_messages {
            message_markdown
                .entry(id)
                .or_insert_with(MarkdownView::new)
                .seed_streaming_baseline();
        }
        drop(message_markdown);
        // Block parses are keyed by position within the session, so they would
        // be read as another session's blocks.
        let mut activity_markdown = self.activity_markdown.borrow_mut();
        activity_markdown.clear();
        for id in live_reasoning {
            activity_markdown.insert(id, MarkdownView::seeded());
        }
        drop(activity_markdown);
        self.reasoning_window_starts.borrow_mut().clear();
        self.activity_scroll_viewports.borrow_mut().clear();
        self.activity_diffs.borrow_mut().clear();
        self.activity_reads.borrow_mut().clear();
        self.activity_inputs.borrow_mut().clear();
        self.activity_diff_viewports.borrow_mut().clear();
        // A menu still open here would never see its close, and every menu
        // holds the composer's visual focus while open — dropping it would
        // pin the caret on, unblinking, until restart. Park the open ones for
        // the next frame to close properly; this path has no window.
        let orphaned: Vec<_> = self
            .menus
            .borrow_mut()
            .drain()
            .map(|(_, handle)| handle)
            .filter(ContextMenuHandle::is_open)
            .collect();
        self.orphaned_menus.borrow_mut().extend(orphaned);
        self.message_edit = None;
        self.hide_toast();
        self.navigation_rail_reset_generation
            .set(self.navigation_rail_reset_generation.get().wrapping_add(1));
        self.transcript_anchor.set(None);
        self.transcript_anchor_end_space.set(Pixels::ZERO);
        self.transcript_anchor_following.set(false);
    }

    pub(super) fn reset_session_runtime(&mut self, session_id: Uuid) {
        self.stop_context_fetch(session_id);
        self.cancel_host_tools_for_caller(
            session_id,
            host_tools::CancelDisposition::SuppressReply,
        );
        if let Some(runtime) = self.runtimes.remove(&session_id) {
            runtime.driver.cancel();
            runtime.driver.close();
            self.mark_background_work_lost(session_id);
        }
    }

    fn remember_selected_model_traits(&mut self) {
        let Some((provider, model, reasoning_effort, service_tier, context_window)) =
            self.selected_session().and_then(|session| {
                Some((
                    session.provider,
                    self.model_for_session(session)?.to_owned(),
                    session.reasoning_effort.clone(),
                    session.service_tier.clone(),
                    session.context_window.clone(),
                ))
            })
        else {
            return;
        };
        self.state.remember_model_traits(
            provider,
            &model,
            reasoning_effort,
            service_tier,
            context_window,
        );
    }

    pub(super) fn choose_model(
        &mut self,
        provider: ProviderKind,
        model: String,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, provider_changed)) = self
            .selected_session()
            .filter(|session| {
                session.can_choose_model(provider)
                    && (session.provider != provider
                        || session.model.as_deref() != Some(model.as_str()))
            })
            .map(|session| (session.id, session.provider != provider))
        else {
            return;
        };

        self.remember_selected_model_traits();
        let (reasoning_effort, service_tier, context_window) =
            self.state.model_traits_for(provider, &model);
        if let Some(session) = self.selected_session_mut() {
            session.provider = provider;
            session.model = Some(model);
            if provider_changed {
                session.agent_preset = None;
            }
            session.reasoning_effort = reasoning_effort;
            session.service_tier = service_tier;
            session.context_window = context_window;
            self.state.remember_session_model_selection(session_id);
            if !self.state.model_picker_favorites_only {
                self.model_picker_tab = ModelPickerTab::Provider(provider);
            }
            // A different provider is a different binary and protocol; only a
            // model change within one provider can be applied in session.
            if provider_changed {
                self.reset_session_runtime(session_id);
                // A different provider is also a different command registry.
                self.refresh_composer_sources(cx);
            } else {
                self.apply_session_options(session_id, cx);
            }
            self.save();
            self.maybe_refresh_plan_usage(cx);
            cx.notify();
        }
    }

    /// Primary modifier + /: toggle the composer's model picker as if its chip were clicked.
    pub(super) fn toggle_model_picker_action(
        &mut self,
        _: &ToggleModelPicker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A group's models belong to its members.
        if self.settings_page.is_some()
            || self.selected_session().is_some_and(AgentSession::is_group)
        {
            return;
        }
        if !self
            .selected_session()
            .is_some_and(|session| session.can_choose_model(session.provider))
        {
            return;
        }
        let menus = self.menus.borrow();
        let Some(handle) = menus.get(MODEL_PICKER_MENU_ID).cloned() else {
            return;
        };
        // A keyboard toggle produces no mouse-down for another open menu's
        // dismiss-on-down-out to see, so close the rest here.
        let other_open: Vec<_> = menus
            .iter()
            .filter(|(id, other)| id.as_ref() != MODEL_PICKER_MENU_ID && other.is_open())
            .map(|(_, other)| other.clone())
            .collect();
        drop(menus);
        // The picker's toggle observers update this entity, so the toggle has
        // to run after this listener releases it.
        window.defer(cx, move |window, cx| {
            for menu in other_open {
                menu.close(window, cx);
            }
            crate::ui::menu::toggle_popover(&handle, MenuAlign::AboveLeft, window, cx);
        });
    }

    /// Discovery is not requested here: launch already requested it for every
    /// installed provider, so tabs only ever switch between loaded lists.
    pub(super) fn select_model_picker_tab(&mut self, tab: ModelPickerTab, cx: &mut Context<Self>) {
        if self.model_picker_tab != tab {
            self.model_picker_tab = tab;
            let favorites_only = tab == ModelPickerTab::Favorites;
            if self.state.model_picker_favorites_only != favorites_only {
                self.state.model_picker_favorites_only = favorites_only;
                self.save();
            }
            if let ModelPickerTab::Provider(provider) = tab {
                // Selecting a rail re-runs that provider's catalog discovery,
                // so each tab is fresh when viewed without probing every
                // provider on open.
                self.refresh_provider_model_discovery(provider);
            }
            // A different tab renumbers the rows under the keyboard cursor,
            // and would otherwise inherit the old tab's scroll offset.
            self.model_picker_highlight = None;
            self.reveal_selected_picker_model();
            cx.notify();
        }
    }

    /// A sidebar rail click is an explicit "show me this tab": it exits search
    /// mode even when the clicked tab is already selected. A live query spans
    /// every provider and hides which tab is selected, so a click that left
    /// the query in place would visibly do nothing — `select_model_picker_tab`
    /// also bails when the tab is unchanged, which is exactly the state that
    /// query leaves it in. Clearing the field first emits an edit, which
    /// resets the keyboard highlight and re-reveals the current model under
    /// the now-unfiltered list.
    pub(super) fn select_model_picker_tab_from_rail(
        &mut self,
        tab: ModelPickerTab,
        cx: &mut Context<Self>,
    ) {
        self.model_search.update(cx, |input, cx| input.clear(cx));
        self.select_model_picker_tab(tab, cx);
    }

    pub(super) fn toggle_favorite_model(
        &mut self,
        provider: ProviderKind,
        model: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self
            .state
            .favorite_models
            .iter()
            .position(|favorite| favorite.provider == provider && favorite.model == model)
        {
            self.state.favorite_models.remove(index);
        } else {
            self.state
                .favorite_models
                .push(FavoriteModel { provider, model });
        }
        self.save();
        cx.notify();
    }

    pub(super) fn set_runtime_mode(&mut self, mode: RuntimeMode, cx: &mut Context<Self>) {
        if let Some(group_id) = self
            .selected_session()
            .filter(|session| session.is_group())
            .map(|session| session.id)
        {
            self.set_group_access_mode(group_id, Some(mode), cx);
            return;
        }
        let Some((session_id, session_changed)) = self
            .selected_session()
            .filter(|session| session.provider.capabilities().supports_access_mode(mode))
            .map(|session| (session.id, session.runtime_mode != mode))
        else {
            return;
        };
        let remembered_changed = self.state.last_runtime_mode != mode;
        if session_changed {
            self.selected_session_mut()
                .expect("selected session still exists")
                .runtime_mode = mode;
            self.cancel_host_tool_writes_for_caller(
                session_id,
                host_tools::CancelDisposition::ReplyError {
                    code: "cancelled",
                    message: "Access mode changed",
                },
            );
            self.apply_session_options(session_id, cx);
        }
        if session_changed || remembered_changed {
            self.state.last_runtime_mode = mode;
            self.save();
            cx.notify();
        }
    }

    pub(super) fn set_plan_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(session) = self.selected_session_mut().filter(|session| {
            session.plan_mode != enabled && session.provider.capabilities().plan_mode
        }) else {
            return;
        };
        let session_id = session.id;
        session.plan_mode = enabled;
        if enabled {
            self.cancel_host_tool_writes_for_caller(
                session_id,
                host_tools::CancelDisposition::ReplyError {
                    code: "read_only_mode",
                    message: "Plan mode enabled; write host tools are disabled",
                },
            );
        } else {
            self.sync_agent_tab_policies_for_caller(session_id);
        }
        // Both providers switch plan mode inside the live session, so this
        // never costs a restart.
        self.apply_session_options(session_id, cx);
        self.save();
        cx.notify();
    }

    /// `/plan <prompt>`: enter plan mode for the turn that prompt starts. The
    /// switch is applied at once and again while that turn is prepared, so
    /// it reaches a live provider before the prompt does.
    pub(super) fn enter_plan_mode_for_submission(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self
            .selected_session()
            .filter(|session| session.provider.capabilities().plan_mode)
            .map(|session| session.id)
        else {
            return;
        };
        self.set_plan_mode(true, cx);
        self.plan_mode_syncs.insert(session_id);
    }

    /// Drop a plan whose provider request died with its turn or runtime. A
    /// plan that ended its turn (Codex) stays until the user decides.
    pub(super) fn clear_blocking_plan(&mut self, session_id: Uuid) {
        if self
            .pending_plans
            .get(&session_id)
            .is_some_and(|plan| plan.request_id.is_some())
        {
            self.pending_plans.remove(&session_id);
        }
    }

    /// Approve the selected session's proposed plan: leave plan mode and
    /// implement it under the session's access mode.
    pub(super) fn implement_plan(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let Some(plan) = self.pending_plans.remove(&session_id) else {
            return;
        };
        let Some(session) = self.state.session_mut(session_id) else {
            return;
        };
        session.plan_mode = false;
        match plan.request_id {
            // Claude is blocked on `ExitPlanMode`; approving it also switches
            // the live session out of plan mode, so no options round trip.
            Some(request_id) => {
                session.status = SessionStatus::Working;
                if let Some(runtime) = self.runtimes.get_mut(&session_id) {
                    runtime
                        .driver
                        .respond_plan(request_id, PlanDecision::Approve);
                    runtime.last_active_at = Instant::now();
                }
            }
            // Codex ended the planning turn; implementing is the next turn,
            // outside plan mode. A live runtime must absorb the mode change
            // before that prompt is written, so the prompt follows the
            // options acknowledgement rather than racing it.
            None => {
                let prompt = ComposerSubmission::plain(tr!("plan.implement_prompt"));
                let options = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| self.session_options(session));
                if let Some(options) = options
                    && let Some(runtime) = self.runtimes.get_mut(&session_id)
                {
                    runtime.options_generation = runtime.options_generation.wrapping_add(1);
                    let driver = runtime.driver.clone();
                    cx.spawn(async move |raku, cx| {
                        let applied = cx
                            .background_executor()
                            .spawn(async move { driver.apply_options(options) })
                            .await;
                        let _ = raku.update(cx, |raku, cx| {
                            if !applied {
                                raku.reset_session_runtime(session_id);
                            }
                            raku.send_plan_implementation(session_id, prompt, cx);
                        });
                    })
                    .detach();
                } else {
                    self.send_plan_implementation(session_id, prompt, cx);
                }
            }
        }
        self.sync_agent_tab_policies_for_caller(session_id);
        self.save();
        cx.notify();
    }

    fn send_plan_implementation(
        &mut self,
        session_id: Uuid,
        prompt: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let busy = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(AgentSession::is_busy);
        if busy {
            self.enqueue_follow_up_submission(session_id, prompt, cx);
        } else {
            self.submit_submission_for_session(session_id, prompt, cx);
        }
    }

    /// While Claude waits on a plan, a message from the composer (or a steered
    /// queued follow-up) is feedback on that plan: the agent stays in plan
    /// mode and revises it. Returns whether the submission was consumed.
    pub(super) fn revise_pending_plan_for(
        &mut self,
        session_id: Uuid,
        submission: &ComposerSubmission,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(request_id) = self
            .pending_plans
            .get(&session_id)
            .and_then(|plan| plan.request_id.clone())
        else {
            return false;
        };
        let provider = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.provider)
            .unwrap_or_default();
        let feedback = self.resolve_skill_submission(
            provider,
            &submission.prompt,
            &submission.transport_tokens(),
        );
        let Some(runtime) = self.runtimes.get_mut(&session_id) else {
            return false;
        };
        self.pending_plans.remove(&session_id);
        runtime
            .driver
            .respond_plan(request_id, PlanDecision::Revise { feedback });
        runtime.last_active_at = Instant::now();
        if let Some(session) = self.state.session_mut(session_id) {
            // The feedback joins the running turn, like a steer.
            session.push_user_message_with_tokens(
                submission.prompt.clone(),
                submission.display_content.clone(),
                submission.attachments.clone(),
                submission.tokens.clone(),
            );
            session.status = SessionStatus::Working;
            session.updated_at = unix_time();
        }
        if self.state.selected_session == Some(session_id) {
            self.remeasure_transcript_tail();
        }
        self.save();
        cx.notify();
        true
    }

    pub(super) fn revise_pending_plan(
        &mut self,
        submission: &ComposerSubmission,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(session_id) = self.state.selected_session else {
            return false;
        };
        self.revise_pending_plan_for(session_id, submission, cx)
    }

    pub(super) fn set_reasoning_effort(&mut self, effort: String, cx: &mut Context<Self>) {
        if let Some(session) = self.selected_session_mut()
            && session.reasoning_effort.as_deref() != Some(effort.as_str())
        {
            let session_id = session.id;
            session.reasoning_effort = Some(effort);
            self.state.remember_session_model_selection(session_id);
            self.remember_selected_model_traits();
            self.apply_session_options(session_id, cx);
            self.save();
            cx.notify();
        }
    }

    pub(super) fn set_service_tier(&mut self, tier: String, cx: &mut Context<Self>) {
        if let Some(session) = self.selected_session_mut()
            && session.service_tier.as_deref() != Some(tier.as_str())
        {
            let session_id = session.id;
            session.service_tier = Some(tier);
            self.state.remember_session_model_selection(session_id);
            self.remember_selected_model_traits();
            self.apply_session_options(session_id, cx);
            self.save();
            cx.notify();
        }
    }

    pub(super) fn set_context_window(&mut self, window: String, cx: &mut Context<Self>) {
        if let Some(session) = self.selected_session_mut()
            && session.context_window.as_deref() != Some(window.as_str())
        {
            let session_id = session.id;
            session.context_window = Some(window);
            self.state.remember_session_model_selection(session_id);
            self.remember_selected_model_traits();
            self.apply_session_options(session_id, cx);
            self.save();
            cx.notify();
        }
    }

    pub(super) fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        self.escape_stop_confirmation.clear();
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        self.cancel_session_turn(session_id, cx);
    }

    /// Stop `session_id`'s running turn, whether or not it is the selected
    /// task. Side chats stop through here from their own panel.
    pub(super) fn cancel_session_turn(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        // A group has no runtime: stopping it stops its round.
        if self.is_group_session(session_id) {
            self.stop_group_round(session_id, cx);
            return;
        }
        // Worktree/checkpoint preparation has no safe interrupt contract. The
        // composer deliberately shows a spinner rather than Stop until the
        // provider runtime exists, and the keyboard action follows the same
        // boundary.
        if self.submission_preparations.contains(&session_id) {
            return;
        }
        self.invalidate_composer_prediction(session_id, cx);
        let retain_runtime = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| retain_runtime_after_cancel(session.provider))
            || self.session_has_live_detached_work(session_id);
        // Goal operations queued behind a starting runtime would set the
        // objective after this stop and begin pursuing it; the user asked to
        // stop, so they leave with the turn.
        self.pending_goal_operations.remove(&session_id);
        self.interrupt_session_compactions(session_id);
        self.drain_owner_request_events(cx);
        self.cancel_host_tools_for_caller(
            session_id,
            host_tools::CancelDisposition::SuppressReply,
        );
        let mut runtime = self.runtimes.remove(&session_id);
        if let Some(runtime) = runtime.as_mut() {
            runtime.cancel_generation = runtime.cancel_generation.saturating_add(1);
            runtime.driver.cancel();
        }
        // Do not leave already-received text in the smoothing queue: once the
        // message is marked complete, a later delta would otherwise create a
        // second assistant bubble. Show the received portion immediately.
        // Buffered turn-completion events also must not start queued
        // follow-ups: the user asked to stop, not to continue.
        let mut keep_runtime = true;
        if let Some(runtime) = runtime.as_mut() {
            Self::collect_runtime_events(runtime);
            while let Some(event) = runtime.pending_events.pop_front() {
                keep_runtime &= self.handle_driver_event(session_id, runtime, event, false, cx);
                if !keep_runtime {
                    break;
                }
            }
        }
        self.pending_queue_drains.retain(|id| *id != session_id);
        let has_active_turn = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(AgentSession::active_turn_id)
            .is_some();
        let previous_kinds = has_active_turn
            .then(|| self.snapshot_selected_transcript_rows(session_id))
            .flatten();
        self.finish_streaming_assistant(session_id);
        self.complete_turn_blocks(session_id);
        self.settle_foreground_work(session_id, BackgroundWorkStatus::Stopped);
        if let Some(runtime) = runtime.as_mut() {
            runtime.stream_phase = None;
            runtime.pending_approvals.clear();
            runtime.pending_user_input = None;
        }
        self.clear_blocking_plan(session_id);
        if has_active_turn {
            let needs_fallback = !self.turn_has_assistant_message(session_id);
            if let Some(session) = self.state.session_mut(session_id) {
                session.status = SessionStatus::Idle;
                if needs_fallback {
                    session.push_message(MessageRole::Assistant, tr!("session.stopped"));
                }
            }
            self.finish_active_turn(session_id, TurnStatus::Interrupted);
        }
        if has_active_turn {
            self.capture_latest_turn_checkpoint_for(session_id);
            self.start_pending_checkpoint_captures(cx);
        }
        if let Some(previous_kinds) = previous_kinds.as_deref() {
            self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
        }
        // A provider runtime owns its process tree. Normally Stop closes that
        // tree and the next prompt resumes the same provider thread with a
        // fresh runtime. A detached process or subagent is the exception: its
        // provider must remain resident so Raku can keep observing and
        // stopping it.
        if retain_runtime && keep_runtime {
            if let Some(runtime) = runtime.take() {
                self.runtimes.insert(session_id, runtime);
            }
        } else if let Some(runtime) = runtime {
            self.stop_context_fetch(session_id);
            runtime.driver.close();
        }
        self.remeasure_transcript_tail();
        self.save();
        // Stopping a task stops the subagents it is waiting on, and stopping
        // a subagent answers the call that is waiting on it.
        self.reconcile_subagents(cx);
        // Stopping a member from its panel settles its place in the round.
        self.reconcile_group_rounds(cx);
        if self.host_tools.has_work() || self.subagents.has_work() {
            signal_event_pump(&self.event_wake_tx);
        }
        cx.notify();
    }

    /// Answer `session_id`'s permission request: the selected session's own,
    /// or one from a subagent or group member working for it.
    pub(super) fn respond_permission(
        &mut self,
        session_id: Uuid,
        request_id: String,
        option_id: String,
        cx: &mut Context<Self>,
    ) {
        let mut responded = false;
        if let Some(runtime) = self.runtimes.get_mut(&session_id) {
            if let Some(pos) = runtime.pending_approvals.iter().position(|approval| {
                matches!(&approval.kind, PendingApprovalKind::Provider(p) if p.request_id == request_id)
            }) {
                runtime.pending_approvals.remove(pos);
            }
            runtime.driver.respond(request_id, option_id);
            responded = true;
        }
        if responded {
            self.restore_session_status_after_approval(session_id);
        }
        cx.notify();
    }

    pub(super) fn sync_user_input_answer(&mut self, cx: &mut Context<Self>) {
        let field = self
            .selected_runtime()
            .and_then(|runtime| runtime.pending_user_input.as_ref())
            .map(|pending| (pending.answer_field(), pending.current_question_is_secret()));
        match field {
            Some((field, masked)) => self.set_user_input_field(Some(field), masked, cx),
            None => self.set_user_input_field(None, false, cx),
        }
    }

    /// Show a question's answer and placeholder in the shared answer field;
    /// `None` empties it.
    pub(super) fn set_user_input_field(
        &self,
        field: Option<(String, String)>,
        masked: bool,
        cx: &mut Context<Self>,
    ) {
        let (answer, placeholder) =
            field.unwrap_or_else(|| (String::new(), tr!("user_input.other_placeholder")));
        self.user_input_answer.update(cx, |input, cx| {
            input.set_masked(masked, cx);
            input.set_placeholder(placeholder, cx);
            input.set_content(answer, cx);
        });
    }

    pub(super) fn update_user_input_custom_answer(
        &mut self,
        answer: impl AsRef<str>,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let Some(pending) = self
            .runtimes
            .get_mut(&session_id)
            .and_then(|runtime| runtime.pending_user_input.as_mut())
        else {
            return;
        };
        let Some(question) = pending.current_question() else {
            return;
        };
        if question.fixed_options && !question.options.is_empty() {
            return;
        }
        let question_id = question.id.clone();
        let answer = answer.as_ref().to_owned();
        if answer.trim().is_empty() {
            pending.custom_answers.remove(&question_id);
        } else {
            pending.custom_answers.insert(question_id.clone(), answer);
            pending.selections.remove(&question_id);
        }
        cx.notify();
    }

    pub(super) fn submit_user_input_custom_answer(
        &mut self,
        answer: String,
        cx: &mut Context<Self>,
    ) {
        if answer.trim().is_empty() {
            return;
        }
        self.update_user_input_custom_answer(answer, cx);
        self.advance_user_input(cx);
    }

    pub(super) fn select_user_input_option(&mut self, label: String, cx: &mut Context<Self>) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let Some(pending) = self
            .runtimes
            .get_mut(&session_id)
            .and_then(|runtime| runtime.pending_user_input.as_mut())
        else {
            return;
        };
        let Some((question_id, multi_select, optional)) = pending
            .current_question()
            .map(|question| (question.id.clone(), question.multi_select, question.optional))
        else {
            return;
        };
        let selected = pending.selections.entry(question_id.clone()).or_default();
        if multi_select {
            if let Some(index) = selected.iter().position(|answer| answer == &label) {
                selected.remove(index);
            } else {
                selected.push(label);
            }
        } else if optional && selected.len() == 1 && selected[0] == label {
            selected.clear();
        } else {
            selected.clear();
            selected.push(label);
        }
        if selected.is_empty() {
            pending.selections.remove(&question_id);
        }
        pending.custom_answers.remove(&question_id);
        self.user_input_answer
            .update(cx, |input, cx| input.clear(cx));
        cx.notify();
    }

    pub(super) fn previous_user_input(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let Some(pending) = self
            .runtimes
            .get_mut(&session_id)
            .and_then(|runtime| runtime.pending_user_input.as_mut())
        else {
            return;
        };
        if pending.question_index == 0 {
            return;
        }
        pending.question_index -= 1;
        self.sync_user_input_answer(cx);
        cx.notify();
    }

    pub(super) fn advance_user_input(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let should_submit = {
            let Some(pending) = self
                .runtimes
                .get_mut(&session_id)
                .and_then(|runtime| runtime.pending_user_input.as_mut())
            else {
                return;
            };
            if !pending.can_advance() {
                return;
            }
            if pending.question_index + 1 < pending.questions.len() {
                pending.question_index += 1;
                false
            } else {
                true
            }
        };

        if should_submit {
            let Some(pending) = self
                .runtimes
                .get_mut(&session_id)
                .and_then(|runtime| runtime.pending_user_input.take())
            else {
                return;
            };
            self.set_user_input_field(None, false, cx);
            match pending.delivery {
                UserInputDelivery::Request | UserInputDelivery::CancellableRequest => {
                    let answers = pending.answers();
                    if let Some(runtime) = self.runtimes.get(&session_id) {
                        runtime
                            .driver
                            .respond_user_input(pending.request_id, answers);
                    }
                    if let Some(session) = self.state.session_mut(session_id) {
                        session.status = SessionStatus::Working;
                    }
                }
                // The provider is not waiting on a reply, but the turn that
                // asked usually still is running and wants the answer: steer
                // it into that turn rather than queueing it behind the very
                // work it should shape. An idle session starts a new turn, and
                // one that cannot be steered falls back to the queue.
                UserInputDelivery::Message => {
                    if pending.questions.iter().any(|question| question.secret) {
                        return;
                    }
                    let message = pending.answer_message();
                    self.steer_composer_submission(ComposerSubmission::plain(message), cx);
                }
            }
        } else {
            self.sync_user_input_answer(cx);
        }
        cx.notify();
    }

    /// Close a dismissible prompt without answering. Async questions simply
    /// close; a cancellable extension dialog sends an empty reply so the
    /// extension resolves as cancelled without aborting the turn.
    pub(super) fn dismiss_user_input(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let Some(pending) = self.runtimes.get_mut(&session_id).and_then(|runtime| {
            runtime
                .pending_user_input
                .as_ref()
                .is_some_and(|pending| pending.delivery.is_dismissible())
                .then(|| runtime.pending_user_input.take())
                .flatten()
        }) else {
            return;
        };
        self.set_user_input_field(None, false, cx);
        if pending.delivery == UserInputDelivery::CancellableRequest {
            if let Some(runtime) = self.runtimes.get(&session_id) {
                runtime
                    .driver
                    .respond_user_input(pending.request_id, Vec::new());
            }
            if let Some(session) = self.state.session_mut(session_id) {
                session.status = SessionStatus::Working;
            }
        }
        cx.notify();
    }

    pub(super) fn add_project(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("project.add_project").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| {
                    if let Some(project_id) = this
                        .state
                        .projects
                        .iter()
                        .find(|p| p.path == path)
                        .map(|project| project.id)
                    {
                        this.state.removed_project_ids.remove(&project_id);
                        this.browse_project(SidebarProjectFilter::Project(project_id), cx);
                        return;
                    }
                    let project = Project::from_path(path);
                    let project_id = project.id;
                    this.state.projects.push(project);
                    this.browse_project(SidebarProjectFilter::Project(project_id), cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn create_projectless_session(&mut self, cx: &mut Context<Self>) {
        if let Some(draft_id) = self
            .state
            .sessions
            .iter()
            .find(|session| {
                session.is_task_draft()
                    && self.state.projects.iter().any(|project| {
                        project.id == session.project_id
                            && project.is_projectless()
                            && !crate::projectless::is_legacy_root_path(&project.path)
                    })
            })
            .map(|session| session.id)
        {
            self.state.refresh_new_session_model_selection(draft_id);
            self.select_session(draft_id, cx);
            return;
        }

        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace.request(
                        raku_client::WorkspaceOperation::CreateProjectlessWorkspace {
                            prompt: None,
                        },
                    )? {
                        raku_client::WorkspaceResult::ProjectlessWorkspace { cwd } => Ok(cwd),
                        _ => anyhow::bail!("the daemon returned an invalid projectless response"),
                    }
                })
                .await;
            let _ = raku.update(cx, |raku, cx| match result {
                Ok(cwd) => {
                    let mut project = Project::from_path(cwd);
                    project.name = Project::PROJECTLESS_NAME.to_owned();
                    let project_id = project.id;
                    raku.state.projects.push(project);
                    raku.create_session_for(project_id, cx);
                }
                Err(error) => {
                    raku.show_toast(tr!("errors.create_projectless_task", error = error));
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_task_carries_the_current_tasks_access_mode() {
        let mut current = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        current.runtime_mode = RuntimeMode::Ask;

        assert_eq!(
            new_task_runtime_mode(Some(&current), RuntimeMode::FullAccess),
            RuntimeMode::Ask
        );
        assert_eq!(
            new_task_runtime_mode(None, RuntimeMode::AutoAcceptEdits),
            RuntimeMode::AutoAcceptEdits
        );
    }

    #[test]
    fn new_task_navigation_reuses_a_draft_from_the_current_project() {
        let project_id = Uuid::new_v4();
        let draft = AgentSession::new(project_id, ProviderKind::Codex);
        let mut started = AgentSession::new(project_id, ProviderKind::Claude);
        started.begin_turn("Existing task");
        let mut navigation = SessionNavigation::default();

        navigation.remember_new_task(draft.id);
        navigation.visit(Some(draft.id), started.id);

        assert_eq!(
            navigation.remembered_new_task(&[draft.clone(), started], project_id),
            Some(draft.id)
        );
    }

    #[test]
    fn new_task_navigation_does_not_reopen_a_draft_from_another_project() {
        let draft = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let current_project_id = Uuid::new_v4();
        let mut navigation = SessionNavigation::default();

        navigation.remember_new_task(draft.id);

        assert_eq!(
            navigation.remembered_new_task(&[draft], current_project_id),
            None
        );
    }

    #[test]
    fn new_task_navigation_does_not_reopen_a_started_or_removed_draft() {
        let project_id = Uuid::new_v4();
        let mut draft = AgentSession::new(project_id, ProviderKind::Codex);
        let mut navigation = SessionNavigation::default();
        navigation.remember_new_task(draft.id);

        draft.begin_turn("Start it");
        assert_eq!(
            navigation.remembered_new_task(&[draft.clone()], project_id),
            None
        );

        navigation.remove(draft.id);
        assert_eq!(navigation.new_task, None);
    }

    #[test]
    fn stopping_releases_the_runtimes_that_cannot_be_interrupted_in_place() {
        assert!(!retain_runtime_after_cancel(ProviderKind::Codex));
        for provider in ProviderKind::ALL {
            if provider != ProviderKind::Codex {
                assert!(retain_runtime_after_cancel(provider));
            }
        }
    }
}
