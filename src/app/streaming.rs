use super::*;

impl Raku {
    /// Title for a turn-end banner, or `None` when the user is already
    /// looking at the task's project. A banner is due when Raku is in the
    /// background, or when the task belongs to a project other than the
    /// selected one — the sidebar dot alone is easy to miss there.
    pub(super) fn turn_end_notification_title(&self, session_id: Uuid, cx: &App) -> Option<String> {
        let session = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)?;
        // Child sessions (side chats, subagents, group members) never announce
        // themselves as finished tasks; a group notifies once its round settles.
        if session.is_child() {
            return None;
        }
        self.task_notification_title(session, cx)
    }

    /// Announce that `session_id` is blocked on the user — a permission
    /// prompt, a question, or a plan awaiting approval — under the same
    /// conditions as a turn-end banner. A side chat or subagent blocks the
    /// task it belongs to, so the banner names that task and opens it.
    pub(super) fn notify_waiting_for_user(&self, session_id: Uuid, body: String, cx: &App) {
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return;
        };
        let task = session
            .parent_session()
            .and_then(|parent| {
                self.state
                    .sessions
                    .iter()
                    .find(|session| session.id == parent)
            })
            .unwrap_or(session);
        if let Some(title) = self.task_notification_title(task, cx) {
            crate::platform::show_task_notification(&task_notification_tag(task.id), &title, &body);
        }
    }

    fn task_notification_title(&self, session: &AgentSession, cx: &App) -> Option<String> {
        let other_project = self.state.selected_project != Some(session.project_id);
        if cx.active_window() == Some(self.window_handle.into()) && !other_project {
            return None;
        }
        let title = if session.display_title() == AgentSession::DEFAULT_TITLE {
            tr!("session.new_task")
        } else {
            session.display_title().to_owned()
        };
        let project = other_project
            .then(|| {
                self.state
                    .projects
                    .iter()
                    .find(|project| project.id == session.project_id)
            })
            .flatten()
            .filter(|project| !project.is_projectless());
        Some(match project {
            Some(project) => format!("{} · {title}", project.name),
            None => title,
        })
    }

    pub(super) fn finish_streaming_assistant(&mut self, session_id: Uuid) {
        if let Some(session) = self.state.session_mut(session_id) {
            for message in &mut session.messages {
                if message.role == MessageRole::Assistant && message.streaming {
                    message.streaming = false;
                }
            }
        }
    }

    pub(super) fn append_text_delta(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        delta: String,
    ) {
        let previous_phase = runtime.stream_phase;
        let continuing = previous_phase == Some(StreamPhase::Text);
        if !continuing && delta.trim().is_empty() {
            // Claude Code emits whitespace-only text blocks (`"\n\n"`) between
            // consecutive tool calls. Starting a message for one would put an
            // empty row between activity groups, so leave the phase where it
            // is and let the next activity stay in the current cluster too.
            return;
        }
        if previous_phase == Some(StreamPhase::Reasoning) {
            self.complete_reasoning_activity(session_id);
        }
        append_text_delta_to_session(&mut self.state.sessions, session_id, continuing, delta);
        self.state.mark_session_dirty(session_id);
        runtime.stream_phase = Some(StreamPhase::Text);
    }

    fn complete_reasoning_activity(&mut self, session_id: Uuid) {
        if let Some(session) = self.state.session_mut(session_id) {
            complete_session_reasoning(session);
        }
    }

    pub(super) fn append_reasoning_delta(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        delta: String,
    ) {
        if let Some(session) = self.state.session_mut(session_id)
            && append_session_reasoning(session, runtime.stream_phase, delta, unix_time_millis())
        {
            runtime.stream_phase = Some(StreamPhase::Reasoning);
        }
    }

    pub(super) fn update_activity(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        item: ActivityItem,
    ) {
        let mut changed_block = None;
        if let Some(session) = self.state.session_mut(session_id) {
            let replaced = !item.file_changes.is_empty();
            let needs_measure =
                item.kind == ActivityKind::ImageGeneration || item.is_review_report();
            let (id, inserted) = update_session_activity(session, runtime.stream_phase, item);
            if needs_measure {
                changed_block = session
                    .transcript_blocks
                    .iter()
                    .position(|block| block.activities.iter().any(|activity| activity.id == id));
            }
            if inserted {
                runtime.stream_phase = Some(StreamPhase::Activity);
            }
            if replaced {
                self.activity_diffs.borrow_mut().remove(&id);
            }
        }
        // Images and reviews can finish after parallel work has advanced
        // beyond the small streaming tail. Invalidate only the affected row.
        if self.state.selected_session == Some(session_id)
            && let Some(block) = changed_block
        {
            self.sync_transcript_rows();
            if let Some(row) = self
                .transcript_row_kinds
                .borrow()
                .iter()
                .position(|row| *row == TranscriptRowKind::TurnBlock(block))
            {
                self.remeasure_transcript_rows(row..row + 1);
            }
        }
    }

    pub(super) fn complete_turn_blocks(&mut self, session_id: Uuid) {
        if let Some(session) = self.state.session_mut(session_id) {
            finish_session_activities(session, unix_time_millis());
        }
    }

    pub(super) fn turn_has_assistant_message(&self, session_id: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| {
                let Some(turn_id) = session.active_turn_id() else {
                    return false;
                };
                // An interim reply cannot stand in for a missing or failed
                // answer to a report that arrived later.
                session
                    .messages
                    .iter()
                    .enumerate()
                    .rev()
                    .take_while(|(index, message)| {
                        message.turn_id == Some(turn_id)
                            && !is_embedded_report(&session.messages, &session.turns, *index)
                    })
                    .any(|(_, message)| message.role == MessageRole::Assistant)
            })
    }

    /// Whether the running turn was prompted — a provider-started wake has no
    /// user message of its own.
    pub(super) fn active_turn_has_user_message(&self, session_id: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| {
                let turn_id = session.active_turn_id()?;
                Some(session.messages.iter().any(|message| {
                    message.turn_id == Some(turn_id) && message.role == MessageRole::User
                }))
            })
            .unwrap_or(false)
    }

    pub(super) fn accepts_turn_output(&mut self, session_id: Uuid) -> bool {
        // The turn begins at submission accept, before its prompt has reached
        // any provider. While preparation is still running, a reused runtime
        // could only be draining leftovers of a settled turn — output landing
        // in the new turn then would attribute stale text to it.
        if self.submission_preparations.contains(&session_id) {
            return false;
        }
        self.state
            .session_mut(session_id)
            .is_some_and(session_accepts_turn_output)
    }

    /// Returns whether the runtime should remain attached after this event.
    ///
    /// `allow_queue_drain` is false when the caller is flushing buffered
    /// events for a turn the user just stopped: a settling event must not
    /// start queued follow-ups then, because the user asked to stop, not to
    /// continue.
    pub(super) fn handle_driver_event(
        &mut self,
        session_id: Uuid,
        runtime: &mut SessionRuntime,
        event: DriverEvent,
        allow_queue_drain: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(
            event,
            DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { .. })
        ) {
            runtime.last_active_at = Instant::now();
        }
        if quiet_turn::is_provider_response(&event) {
            runtime.last_response_at = Instant::now();
        }
        // A successful provider reply can be interim. Reuse the native
        // background wait UI, but Raku owns the wake for delegated tools.
        let event = if let DriverEvent::TurnFinished { success, .. } = &event
            && allow_queue_drain
            && let Some(session) = self.state.sessions.iter().find(|s| s.id == session_id)
            && session.active_turn_id().is_some()
            && runtime.subagent_handoff.park_on_finish(
                *success,
                self.awaiting_subagent_reports(session) || runtime.has_pending_report_steer(),
            ) {
            DriverEvent::TurnParked
        } else {
            event
        };
        match event {
            DriverEvent::RuntimeEventCursorAdvanced(cursor) => {
                if let Some(session) = self.state.session_mut(session_id) {
                    session.runtime_event_cursor = Some(cursor);
                }
            }
            DriverEvent::Connected { provider_cursor } => {
                runtime.last_driver_error = None;
                runtime.last_background_refresh_at = Instant::now();
                runtime.driver.refresh_background_work();
                if let Some(session) = self.state.session_mut(session_id) {
                    if let Some(ProviderResumeCursor::Claude {
                        resume_at: Some(message_id),
                        ..
                    }) = &provider_cursor
                    {
                        session.mark_active_turn_provider_resume_at(message_id.clone());
                    }
                    session.provider_cursor = provider_cursor;
                    if session.status == SessionStatus::Connecting {
                        session.status = SessionStatus::Working;
                    }
                }
            }
            DriverEvent::LaunchManifest(manifest) => {
                self.record_context_manifest(session_id, *manifest, cx);
            }
            DriverEvent::PromptInjected(injection) => {
                self.record_context_injection(session_id, injection, cx);
            }
            DriverEvent::RakuToolsUpdated(tools) => {
                self.record_raku_tool_context(session_id, *tools, cx);
            }
            DriverEvent::ContextBreakdownUpdated(breakdown) => {
                self.record_context_breakdown(session_id, *breakdown, cx);
            }
            DriverEvent::ContextBreakdownFailed(error) => {
                self.record_context_error(session_id, error, cx);
            }
            DriverEvent::AgentPresetSelected(agent_preset) => {
                if let Some(session) = self.state.session_mut(session_id) {
                    session.agent_preset = agent_preset;
                }
            }
            DriverEvent::PermissionModeUpdated { mode, plan_mode } => {
                let transition = if let Some(session) = self.state.session_mut(session_id) {
                    let prev_mode = session.runtime_mode;
                    let prev_plan = session.plan_mode;
                    if let Some(mode) = mode {
                        session.runtime_mode = mode;
                    }
                    session.plan_mode = plan_mode;
                    let next_mode = session.runtime_mode;
                    self.state.mark_session_dirty(session_id);
                    Some((prev_mode, prev_plan, next_mode, plan_mode))
                } else {
                    None
                };
                if let Some((prev_mode, prev_plan, next_mode, next_plan)) = transition {
                    self.withdraw_terminal_write_trust_if_tightened(
                        session_id, prev_mode, next_mode,
                    );
                    if !prev_plan && next_plan {
                        self.cancel_host_tool_writes_for_runtime(
                            session_id,
                            runtime,
                            host_tools::CancelDisposition::ReplyError {
                                code: "read_only_mode",
                                message: "Plan mode enabled; write host tools are disabled",
                            },
                        );
                    } else if prev_mode != next_mode {
                        self.cancel_host_tool_writes_for_runtime(
                            session_id,
                            runtime,
                            host_tools::CancelDisposition::ReplyError {
                                code: "cancelled",
                                message: "Access mode changed",
                            },
                        );
                    } else if prev_plan && !next_plan {
                        self.sync_agent_tab_policies_for_caller(session_id);
                    }
                }
            }
            DriverEvent::AutoTitleUpdated(title) => {
                // A quoted side chat's explicit title still wins in display.
                if let Some(session) = self.state.session_mut(session_id) {
                    session.set_auto_title(title);
                }
            }
            DriverEvent::AvailableCommands(names) => {
                if let Some(session) = self
                    .state
                    .session_mut(session_id)
                    .filter(|session| session.available_commands != names)
                {
                    session.available_commands = names;
                    // The drain has no `Context`; the frame loop rebuilds the
                    // drawn index when it sees this.
                    self.composer_sources_stale = true;
                }
            }
            DriverEvent::TurnOutputReset => {
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                if let Some(session) = self.state.session_mut(session_id) {
                    session.clear_active_turn_output();
                }
                runtime.stream_phase = None;
                self.state.mark_session_dirty(session_id);
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
            }
            DriverEvent::ConversationReset => {
                runtime.composer_prediction = None;
                runtime.pending_approvals.clear();
                self.cancel_host_tools_for_caller(
                    session_id,
                    host_tools::CancelDisposition::SuppressReply,
                );
                if runtime.pending_user_input.take().is_some()
                    && self.state.selected_session == Some(session_id)
                {
                    self.set_user_input_field(None, false, cx);
                }
                runtime.stream_phase = None;
                self.clear_blocking_plan(session_id);
                if let Some(session) = self.state.session_mut(session_id) {
                    session.context_usage = None;
                    session.context_usage_pending = true;
                    if session.status == SessionStatus::Waiting {
                        session.status = if session.active_turn_id().is_some() {
                            SessionStatus::Working
                        } else {
                            SessionStatus::Idle
                        };
                    }
                    for turn in &mut session.turns {
                        turn.provider_resume_at = None;
                    }
                    self.state.mark_session_dirty(session_id);
                }
            }
            DriverEvent::TurnStarted => {
                runtime.subagent_handoff.parked = false;
                if runtime.subagent_handoff.continuation_pending
                    && let Some(session) = self.state.session_mut(session_id)
                {
                    runtime.subagent_handoff.confirm_continuation(session);
                }
                if let Some(pred) = runtime.composer_prediction.as_mut()
                    && !pred.consumed
                {
                    pred.consumed = true;
                    pred.text = None;
                }
                runtime.last_driver_error = None;
                let turn_options = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| self.turn_model_options(session));
                if let Some(session) = self.state.session_mut(session_id) {
                    if session.active_turn_id().is_some() {
                        // Covers submissions and the optimistic pursuit turn
                        // a `/goal` began: the provider's start confirms it.
                        session.mark_active_turn_provider_started();
                        session.status = SessionStatus::Working;
                    } else if matches!(session.provider, ProviderKind::Codex | ProviderKind::Claude)
                    {
                        // Some providers start turns on their own: Codex goal
                        // continuation pursues an active goal whenever the
                        // thread is idle, Claude Code re-enters the model
                        // once a backgrounded command, subagent or monitor
                        // settles. Give the turn a transcript home —
                        // there is no user message for it — so its work
                        // streams in instead of being dropped.
                        session.begin_provider_turn();
                        session.mark_active_turn_provider_started();
                        session.status = SessionStatus::Working;
                        self.state.mark_session_dirty(session_id);
                    }
                    if let Some(session) = self.state.session_mut(session_id)
                        && let Some(turn) = session.turns.last_mut()
                        && turn.status == TurnStatus::Running
                        && let Some((model, effort)) = turn_options
                    {
                        turn.model = turn.model.take().or(model);
                        turn.reasoning_effort = turn.reasoning_effort.take().or(effort);
                    }
                }
            }
            DriverEvent::TurnParked => {
                // The reply ended while detached work the provider will wake
                // the session for is still running. The turn stays open for
                // that wake; only its streaming state settles, and the session
                // shows the wait instead of a finish. A prompted turn announces
                // the wait once; a wake that parks again stays quiet.
                if self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .and_then(AgentSession::active_turn_id)
                    .is_none()
                {
                    return true;
                }
                self.settle_foreground_work(session_id, BackgroundWorkStatus::Completed);
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                let announce = !runtime.subagent_handoff.parked
                    && !runtime.park_announced
                    && self.active_turn_has_user_message(session_id);
                let task_notification = announce
                    .then(|| self.turn_end_notification_title(session_id, cx))
                    .flatten();
                self.finish_streaming_assistant(session_id);
                self.complete_turn_blocks(session_id);
                runtime.stream_phase = None;
                runtime.park_announced = true;
                if let Some(session) = self.state.session_mut(session_id) {
                    session.status = SessionStatus::Background;
                    session.updated_at = unix_time();
                }
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
                if let Some(title) = task_notification {
                    crate::platform::show_task_notification(
                        &task_notification_tag(session_id),
                        &title,
                        &tr!("session.turn_waiting_background"),
                    );
                }
            }
            DriverEvent::TextDelta(delta) => {
                if self.accepts_turn_output(session_id) {
                    self.append_text_delta(session_id, runtime, delta);
                }
            }
            DriverEvent::ReasoningDelta(delta) => {
                if self.accepts_turn_output(session_id) {
                    self.append_reasoning_delta(session_id, runtime, delta);
                }
            }
            DriverEvent::ReasoningStarted { id, timestamp_ms } => {
                if self.accepts_turn_output(session_id)
                    && let Some(session) = self.state.session_mut(session_id)
                {
                    start_session_reasoning(session, runtime.stream_phase, id, timestamp_ms);
                    runtime.stream_phase = Some(StreamPhase::Reasoning);
                }
            }
            DriverEvent::ReasoningBlockDelta { id, delta } => {
                if self.accepts_turn_output(session_id)
                    && let Some(session) = self.state.session_mut(session_id)
                {
                    append_session_reasoning_block(
                        session,
                        runtime.stream_phase,
                        id,
                        delta,
                        unix_time_millis(),
                    );
                    runtime.stream_phase = Some(StreamPhase::Reasoning);
                }
            }
            DriverEvent::ReasoningCompleted {
                id,
                timestamp_ms,
                content,
            } => {
                if self.accepts_turn_output(session_id)
                    && let Some(session) = self.state.session_mut(session_id)
                {
                    finish_session_reasoning_block(
                        session,
                        runtime.stream_phase,
                        id,
                        content,
                        timestamp_ms,
                    );
                }
            }
            DriverEvent::Activity {
                id,
                kind,
                title,
                detail,
                complete,
            } => {
                if self.accepts_turn_output(session_id) {
                    let refresh_branch = should_refresh_branch_after_activity(kind, complete)
                        && self.state.selected_session == Some(session_id);
                    let item = ActivityItem::new(id, kind, title, detail, complete);
                    self.observe_foreground_command_activity(session_id, &item);
                    self.update_activity(session_id, runtime, item);
                    if refresh_branch {
                        self.refresh_selected_branch_snapshot(cx);
                    }
                }
            }
            DriverEvent::CompactionUpdated(item) => {
                use raku_protocol::compaction::CompactionStatus;
                let completed = item.status != CompactionStatus::Running;
                let succeeded = item.status == CompactionStatus::Completed;
                let resume_queue = matches!(
                    item.status,
                    CompactionStatus::Completed | CompactionStatus::Unconfirmed
                );
                let id = item.id.clone();
                let (was_active, previous_status) = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| {
                        let previous = session
                            .transcript_blocks
                            .iter()
                            .rev()
                            .flat_map(|block| block.activities.iter().rev())
                            .filter_map(|activity| activity.compaction.as_ref())
                            .find(|old| old.id == id)
                            .map(|old| old.status);
                        (
                            session.active_compaction.as_deref() == Some(id.as_str()),
                            previous,
                        )
                    })
                    .unwrap_or((false, None));
                if !completed
                    && previous_status.is_some_and(|status| status != CompactionStatus::Running)
                {
                    return true;
                }
                // Estimated post-compaction counts belong on the milestone;
                // the occupancy gauge waits for a measured provider update.
                let after = item.after_tokens.filter(|_| !item.after_tokens_estimated);
                if let Some(session) = self.state.session_mut(session_id) {
                    if !completed {
                        session.active_compaction = Some(id.clone());
                    } else if session.active_compaction.as_deref() == Some(&id) {
                        session.active_compaction = None;
                    }
                    if succeeded && previous_status != Some(CompactionStatus::Completed) {
                        session.context_usage_pending = after.is_none();
                        if let Some(tokens) = after {
                            session.context_usage.get_or_insert_default().tokens = tokens;
                        }
                    }
                }
                self.update_activity(session_id, runtime, ActivityItem::from_compaction(item));
                self.state.mark_session_dirty(session_id);
                if completed
                    && self
                        .pending_compactions
                        .get(&session_id)
                        .is_some_and(|request| request.id == id)
                {
                    self.pending_compactions.remove(&session_id);
                }
                if resume_queue && was_active && allow_queue_drain {
                    self.pending_queue_drains.push(session_id);
                }
            }
            DriverEvent::RichActivity(item) => {
                if self.accepts_turn_output(session_id) {
                    let refresh_branch =
                        should_refresh_branch_after_activity(item.kind, item.complete)
                            && self.state.selected_session == Some(session_id);
                    self.observe_foreground_command_activity(session_id, &item);
                    // Plan steps only ever ride rich activities (Claude's
                    // TaskCreate/TaskUpdate result, Codex's plan update).
                    // They feed the pinned task list; as transcript rows
                    // they only repeated it, one row per update.
                    self.observe_plan_steps(session_id, &item);
                    if item.kind != ActivityKind::Plan {
                        self.update_activity(session_id, runtime, item);
                    }
                    if refresh_branch {
                        self.refresh_selected_branch_snapshot(cx);
                    }
                }
            }
            DriverEvent::BackgroundWork(event) => {
                // Background work is session state, not turn output. It must
                // survive a settled or rewound turn and therefore bypasses
                // `accepts_turn_output` deliberately.
                self.handle_background_work_event(session_id, event);
            }
            DriverEvent::Permission {
                request_id,
                title,
                detail,
                options,
            } => {
                if self.subagents.is_unattended(session_id) {
                    // Works for a scheduled run, which declines too.
                    match automations::declining_option(&options) {
                        Some(option) => runtime.driver.respond(request_id, option),
                        None => runtime.driver.cancel(),
                    }
                } else if self.accepts_turn_output(session_id) {
                    runtime.pending_approvals.push_back(PendingApproval {
                        requested_at: Instant::now(),
                        kind: PendingApprovalKind::Provider(PendingPermission {
                            request_id,
                            title,
                            detail,
                            options,
                        }),
                    });
                    if let Some(session) = self.state.session_mut(session_id) {
                        session.status = SessionStatus::Waiting;
                    }
                    self.notify_waiting_for_user(session_id, tr!("session.waiting_permission"), cx);
                }
            }
            DriverEvent::SubagentRequested(request) => {
                // Starting a child needs every runtime in place; the drain
                // loop acts on this once it has put them back.
                let req_id = request.request_id.clone();
                if let Some(cached) =
                    self.subagents
                        .queue_owner_request(session_id, runtime.runtime_id, request)
                {
                    runtime.driver.respond_subagent(req_id, cached);
                }
            }
            DriverEvent::HostToolRequested(_) => {}
            DriverEvent::DaemonToolRequested(_) => {}
            DriverEvent::PlanProposed { request_id } => {
                if self.accepts_turn_output(session_id) {
                    let blocking = request_id.is_some();
                    self.pending_plans
                        .insert(session_id, PendingPlan { request_id });
                    if blocking {
                        if let Some(session) = self.state.session_mut(session_id) {
                            session.status = SessionStatus::Waiting;
                        }
                        self.notify_waiting_for_user(session_id, tr!("session.waiting_plan"), cx);
                    }
                }
            }
            DriverEvent::UserInputRequested {
                request_id,
                questions,
                delivery,
            } => {
                // A side chat's or subagent's panel has no question form, so a
                // blocking question there would hang the child (and a task
                // waiting on it) until stopped. Decline it at once; the child
                // was told nobody can answer and proceeds on assumptions.
                let child = self
                    .state
                    .sessions
                    .iter()
                    .any(|session| session.id == session_id && session.is_child());
                if child {
                    if delivery.is_blocking() {
                        runtime.driver.respond_user_input(request_id, Vec::new());
                    }
                } else if self.accepts_turn_output(session_id) && !questions.is_empty() {
                    let pending = PendingUserInput::new(request_id, questions, delivery);
                    if self.state.selected_session == Some(session_id) {
                        self.set_user_input_field(
                            Some(pending.answer_field()),
                            pending.current_question_is_secret(),
                            cx,
                        );
                    }
                    runtime.pending_user_input = Some(pending);
                    // An async question does not block the provider: its turn
                    // keeps running and the answer becomes the next message.
                    // It still surfaces as the turn-end banner once the turn
                    // settles, so only a blocking question announces itself.
                    if delivery.is_blocking() {
                        if let Some(session) = self.state.session_mut(session_id) {
                            session.status = SessionStatus::Waiting;
                        }
                        self.notify_waiting_for_user(
                            session_id,
                            tr!("session.waiting_question"),
                            cx,
                        );
                    }
                } else if delivery.is_blocking() {
                    // A blocking dialog arriving outside an active turn has no
                    // form to answer it; cancel immediately so the provider
                    // does not wait forever.
                    runtime.driver.respond_user_input(request_id, Vec::new());
                }
            }
            DriverEvent::RequestResolved { request_id } => {
                self.cancel_host_tool_by_request_id_for_runtime(
                    session_id,
                    runtime,
                    &request_id,
                    host_tools::CancelDisposition::SuppressReply,
                );
                let blocking_plan = self
                    .pending_plans
                    .get(&session_id)
                    .is_some_and(|plan| plan.request_id.is_some());
                let (cleared_user_input, status_changed) = resolve_pending_request(
                    &mut runtime.pending_approvals,
                    &mut runtime.pending_user_input,
                    blocking_plan,
                    self.state.session_mut(session_id),
                    &request_id,
                );
                if cleared_user_input && self.state.selected_session == Some(session_id) {
                    self.set_user_input_field(None, false, cx);
                }
                if status_changed {
                    self.state.mark_session_dirty(session_id);
                }
            }
            DriverEvent::SteerAccepted { message } => {
                let submission = runtime
                    .pending_steers
                    .iter()
                    .position(|submission| submission.prompt == message)
                    .and_then(|index| runtime.pending_steers.remove(index))
                    // Providers normally echo the exact transport text, but a
                    // normalized echo still acknowledges the oldest pending
                    // steer. Preserve its attachment presentation metadata.
                    .or_else(|| runtime.pending_steers.pop_front())
                    .unwrap_or_else(|| ComposerSubmission::plain(message.clone()));
                runtime
                    .subagent_handoff
                    .delegated_steers
                    .remove(&submission.prompt);
                if submission.is_subagent_report() {
                    // Subsequent text must start after the report, even when
                    // the previous phase also streamed assistant text.
                    self.finish_streaming_assistant(session_id);
                    runtime.stream_phase = None;
                }
                // The provider folded the message into the live turn. Append
                // it to the same turn so the transcript mirrors the provider
                // conversation (no new turn boundary).
                if let Some(session) = self.state.session_mut(session_id) {
                    session.push_user_message_with_tokens(
                        submission.prompt,
                        submission.display_content,
                        submission.attachments,
                        submission.tokens,
                    );
                    session.updated_at = unix_time();
                }
            }
            DriverEvent::SteerRejected { message, reason } => {
                let submission = runtime
                    .pending_steers
                    .iter()
                    .position(|submission| submission.prompt == message)
                    .and_then(|index| runtime.pending_steers.remove(index))
                    .or_else(|| runtime.pending_steers.pop_front())
                    .unwrap_or_else(|| ComposerSubmission::plain(message));
                let (busy, settled_cleanly) = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| {
                        let settled_cleanly = session
                            .turns
                            .last()
                            .is_some_and(|turn| turn.status == TurnStatus::Completed);
                        (session.is_busy(), settled_cleanly)
                    })
                    .unwrap_or((false, false));
                let delegated = runtime
                    .subagent_handoff
                    .delegated_steers
                    .remove(&submission.prompt);
                if allow_queue_drain && busy && delegated {
                    // A provider may reject a steer just before or just after
                    // finishing. Retry the turn's own delegated report as the
                    // continuation in either order; an `/agent` report falls
                    // through to the follow-up queue like any steer.
                    runtime.subagent_handoff.reports.push(submission);
                } else if busy {
                    self.enqueue_follow_up_submission(session_id, submission, cx);
                    let side_chat_visible = self.right_panel_visible
                        && self.right_panel.read(cx).is_side_chat_active(session_id);
                    if self.state.selected_session == Some(session_id) || side_chat_visible {
                        self.show_toast(tr!(
                            "session.steer_rejected",
                            error = compact_driver_error(&reason)
                        ));
                    }
                } else if settled_cleanly {
                    // The turn settled before the steer arrived; run the
                    // message as a fresh turn instead of losing it. Submission
                    // is deferred through the queue-drain pass because this
                    // session's runtime is detached from the map while its
                    // events are handled — an inline submit would spawn a
                    // second driver process only to have it clobbered when the
                    // drain re-inserts the detached runtime.
                    if let Some(session) = self.state.session_mut(session_id) {
                        session
                            .queued_messages
                            .insert(0, submission.into_queued_message());
                    }
                    if allow_queue_drain {
                        self.pending_queue_drains.push(session_id);
                    }
                } else {
                    // The user stopped the turn (or the provider died) before
                    // the steer landed. Keep the message visible and
                    // user-controlled instead of auto-running it.
                    self.enqueue_follow_up_submission(session_id, submission, cx);
                }
            }
            DriverEvent::SteerWithdrawn { message } => {
                let submission = runtime
                    .pending_steers
                    .iter()
                    .position(|submission| submission.prompt == message)
                    .and_then(|index| runtime.pending_steers.remove(index))
                    .or_else(|| runtime.pending_steers.pop_front())
                    .unwrap_or_else(|| ComposerSubmission::plain(message));
                // The provider never saw it: the user stopped the turn, or it
                // ended with the steer still queued. Hand it back exactly like
                // a queued follow-up — visible, editable, and not run on its own
                // unless it was for a subagent whose turn ended well —
                // and without the rejection toast, since nothing failed and a
                // newer turn may already be running. It predates anything
                // queued since, so it goes first.
                let delegated = runtime
                    .subagent_handoff
                    .delegated_steers
                    .remove(&submission.prompt);
                let prompt = submission.prompt.trim();
                if allow_queue_drain
                    && delegated
                    && self
                        .state
                        .sessions
                        .iter()
                        .any(|s| s.id == session_id && s.is_busy())
                {
                    runtime.subagent_handoff.reports.push(submission);
                } else if !prompt.is_empty()
                    && let Some(session) = self.state.session_mut(session_id)
                {
                    session
                        .queued_messages
                        .insert(0, submission.into_queued_message());
                    session.updated_at = unix_time();
                    if allow_queue_drain && subagents::withdrawn_steer_runs_next(session) {
                        self.pending_queue_drains.push(session_id);
                    }
                    self.state.mark_session_dirty(session_id);
                }
            }
            DriverEvent::PlanUsageUpdated(usage) => {
                if let Some(provider) = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| session.provider)
                {
                    let key = usage_meter::PlanUsageKey::Provider(provider);
                    match self.plan_usage.get_mut(&key) {
                        // Claude's turn events and Codex's sparse rolling
                        // `account/rateLimits/updated` notifications can omit
                        // the plan name or unaffected limit buckets; merge into
                        // the existing snapshot instead of wiping them.
                        Some(existing)
                            if matches!(provider, ProviderKind::Claude | ProviderKind::Codex) =>
                        {
                            if usage_meter::merge_plan_usage(existing, usage) {
                                self.plan_usage_checked_at.remove(&key);
                                self.plan_usage_stale.insert(key);
                            }
                        }
                        _ => {
                            self.plan_usage.insert(key, usage);
                        }
                    }
                }
            }
            DriverEvent::GoalUpdated(goal) => {
                // Conversation meta like usage: it applies regardless of turn
                // state, and `None` means the provider cleared the goal.
                if goal.is_some() {
                    self.goal_observed_at.insert(session_id, Instant::now());
                } else {
                    self.goal_observed_at.remove(&session_id);
                }
                if let Some(session) = self.state.session_mut(session_id) {
                    if let Some(goal) = &goal
                        && session.messages.is_empty()
                    {
                        // A goal-first task is named after its objective
                        // until the provider reports a better title.
                        session.set_title_from_prompt(&goal.objective);
                    }
                    if session.thread_goal != goal {
                        session.thread_goal = goal;
                        self.state.mark_session_dirty(session_id);
                    }
                }
            }
            DriverEvent::UsageUpdated {
                context_tokens,
                context_window,
            } => {
                // Meta about the conversation, not turn output: it applies
                // even while a rewound or cancelled turn's tail drains.
                if let Some(session) = self.state.session_mut(session_id) {
                    let usage = session.context_usage.get_or_insert(ContextUsage::default());
                    if let Some(tokens) = context_tokens {
                        usage.tokens = tokens;
                        session.context_usage_pending = false;
                    }
                    if let Some(window) = context_window {
                        usage.window = Some(window);
                    }
                    self.state.mark_session_dirty(session_id);
                }
            }
            DriverEvent::ExtensionNotice { level, message } => {
                // Session-scoped, not turn output: extensions notify from
                // startup, local commands, and timers as often as from a
                // turn, so this deliberately bypasses `accepts_turn_output`.
                let watched = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .is_some_and(session_shows_extension_ui);
                if watched {
                    let item = extension_notice_activity(level, &message);
                    if self.accepts_turn_output(session_id) {
                        self.update_activity(session_id, runtime, item);
                    } else if let Some(session) = self.state.session_mut(session_id)
                        && !repeats_last_notice(session, &item)
                    {
                        push_transcript_activity(session, item, false);
                        session.updated_at = unix_time();
                        self.state.mark_session_dirty(session_id);
                    }
                }
            }
            DriverEvent::ExtensionStatus { key, text } => {
                let watched = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .is_some_and(session_shows_extension_ui);
                if watched {
                    apply_extension_status(&mut runtime.extension_status, key, text);
                }
            }
            DriverEvent::SessionCostUpdated(cost) => {
                // Conversation meta like usage: absolute, so a rewind's lower
                // figure replaces the old one.
                if let Some(session) = self.state.session_mut(session_id)
                    && session.session_cost != Some(cost)
                {
                    session.session_cost = Some(cost);
                    self.state.mark_session_dirty(session_id);
                }
            }
            DriverEvent::PromptSuggestionUpdated {
                completion_token,
                text,
            } => {
                if let Some(pred) = runtime.composer_prediction.as_mut()
                    && pred.completion_token == completion_token
                    && !pred.consumed
                {
                    pred.text = text;
                }
            }
            DriverEvent::TurnFinished {
                success,
                summary,
                completion_token,
            } => {
                self.settle_foreground_work(
                    session_id,
                    if success {
                        BackgroundWorkStatus::Completed
                    } else {
                        BackgroundWorkStatus::Failed
                    },
                );
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                let driver_error = runtime.last_driver_error.take();
                // A settled turn moved the account's rate-limit needles; ask
                // that provider's plan meter to refresh once its backoff
                // allows.
                if let Some(key) = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .and_then(|session| self.plan_usage_key_for_session(session))
                {
                    self.plan_usage_stale.insert(key);
                }
                if self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .and_then(AgentSession::active_turn_id)
                    .is_none()
                {
                    return true;
                }
                let task_notification =
                    self.turn_end_notification_title(session_id, cx)
                        .map(|title| {
                            let body = if success {
                                tr!("session.turn_completed")
                            } else {
                                tr!("session.stopped")
                            };
                            (title, body)
                        });
                self.finish_streaming_assistant(session_id);
                self.complete_turn_blocks(session_id);
                runtime.stream_phase = None;
                runtime.park_announced = false;
                runtime.subagent_handoff = Default::default();
                let compaction_only = !self.active_turn_has_user_message(session_id)
                    && self
                        .state
                        .sessions
                        .iter()
                        .find(|session| session.id == session_id)
                        .is_some_and(|session| {
                            session.transcript_blocks.last().is_some_and(|block| {
                                block.after_message == session.messages.len()
                                    && block
                                        .activities
                                        .last()
                                        .is_some_and(|item| item.compaction.is_some())
                            })
                        });
                let needs_fallback =
                    !self.turn_has_assistant_message(session_id) && !compaction_only;
                if let Some(session) = self.state.session_mut(session_id) {
                    session.status = if success {
                        SessionStatus::Idle
                    } else {
                        SessionStatus::Failed
                    };
                    if needs_fallback && success {
                        session.push_message(
                            MessageRole::Assistant,
                            summary.unwrap_or_else(|| tr!("session.turn_completed")),
                        );
                    } else if needs_fallback {
                        // A failed turn without a reply reads as a plain
                        // headline in error style. The provider's own reason
                        // stays one disclosure away: the toast is transient,
                        // arrives only after the provider's retries, and never
                        // reaches a task that is not selected or a side chat.
                        session.push_error_message(
                            summary.unwrap_or_else(|| tr!("session.stopped_before_response")),
                            driver_error,
                        );
                    }
                }
                self.finish_active_turn(
                    session_id,
                    if success {
                        TurnStatus::Completed
                    } else {
                        TurnStatus::Failed
                    },
                );
                runtime.pending_approvals.clear();
                self.cancel_host_tools_for_caller(
                    session_id,
                    host_tools::CancelDisposition::SuppressReply,
                );
                self.clear_blocking_plan(session_id);
                // An async question outlives the turn that asked it; its
                // answer is what starts the next one.
                if runtime
                    .pending_user_input
                    .as_ref()
                    .is_some_and(|pending| pending.delivery.is_blocking())
                {
                    runtime.pending_user_input = None;
                    if self.state.selected_session == Some(session_id) {
                        self.set_user_input_field(None, false, cx);
                    }
                }
                // The agent may have edited files or switched branches, so the
                // cached view of the workspace is no longer trustworthy. This
                // handler has no `Context`, so the drain loop acts on the flag.
                if self.state.selected_session == Some(session_id) {
                    self.workspace_queries_stale = true;
                }
                runtime.driver.refresh_background_work();
                self.capture_latest_turn_checkpoint_for(session_id);
                if allow_queue_drain && success {
                    // Start the next queued follow-up once the runtime has
                    // been re-inserted so the same process is reused.
                    self.pending_queue_drains.push(session_id);
                }
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
                if let Some((title, body)) = task_notification {
                    crate::platform::show_task_notification(
                        &task_notification_tag(session_id),
                        &title,
                        &body,
                    );
                }
                // Arm/suppress ephemeral composer prediction state only for a
                // clean, user-initiated settlement carrying a completion token.
                runtime.composer_prediction = if success && !compaction_only {
                    completion_token.map(|token| {
                        let suppressed = self.latest_assistant_has_follow_up(session_id);
                        composer_prediction::ComposerPredictionState::new(token, suppressed)
                    })
                } else {
                    None
                };
            }
            DriverEvent::Error(error) => {
                let error = compact_driver_error(&error);
                runtime.last_driver_error = Some(error.clone());
                if self.state.selected_session == Some(session_id) {
                    self.show_toast(error.clone());
                }
                // An optimistic pursuit turn has no submission to fail with.
                // Unwind it so the error cannot strand a spinner; if the
                // pursuit does start later, its own start report recreates
                // the turn.
                self.unwind_unconfirmed_pursuit_turn(session_id);
                let has_active_turn = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .and_then(AgentSession::active_turn_id)
                    .is_some();
                let should_append = has_active_turn
                    && !self.turn_has_assistant_message(session_id)
                    && self
                        .state
                        .sessions
                        .iter()
                        .find(|session| session.id == session_id)
                        .is_some_and(|session| session.status != SessionStatus::Working);
                let mut settled_failed = false;
                if let Some(session) = self.state.session_mut(session_id)
                    && has_active_turn
                {
                    if session.status != SessionStatus::Working {
                        session.status = SessionStatus::Failed;
                        settled_failed = true;
                    }
                    if should_append {
                        let provider = session.provider.display_name();
                        session.push_error_message(
                            tr!("errors.provider_complete_turn", provider = provider),
                            Some(error),
                        );
                    }
                }
                if settled_failed {
                    self.settle_foreground_work(session_id, BackgroundWorkStatus::Failed);
                }
            }
            DriverEvent::ProcessExited => {
                self.stop_context_fetch(session_id);
                self.interrupt_session_compactions(session_id);
                self.mark_background_work_lost(session_id);
                let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
                self.finish_streaming_assistant(session_id);
                self.complete_turn_blocks(session_id);
                runtime.stream_phase = None;
                runtime.pending_approvals.clear();
                self.cancel_host_tools_for_caller(
                    session_id,
                    host_tools::CancelDisposition::SuppressReply,
                );
                if runtime.pending_user_input.take().is_some()
                    && self.state.selected_session == Some(session_id)
                {
                    self.set_user_input_field(None, false, cx);
                }
                self.clear_blocking_plan(session_id);
                let needs_fallback = !self.turn_has_assistant_message(session_id);
                let failure_detail = runtime.last_driver_error.take();
                let should_finish_turn = if let Some(session) = self.state.session_mut(session_id)
                    && session.status.is_busy()
                {
                    session.status = SessionStatus::Failed;
                    session.updated_at = unix_time();
                    if needs_fallback {
                        let provider = session.provider.display_name();
                        session.push_error_message(
                            tr!(
                                "errors.provider_stopped_before_response",
                                provider = provider
                            ),
                            failure_detail,
                        );
                    }
                    true
                } else {
                    false
                };
                let finished_turn = should_finish_turn
                    && self
                        .finish_active_turn(session_id, TurnStatus::Failed)
                        .is_some();
                if finished_turn {
                    self.capture_latest_turn_checkpoint_for(session_id);
                }
                if let Some(previous_kinds) = previous_kinds.as_deref() {
                    self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
                }
                return false;
            }
        }
        if allow_queue_drain
            && runtime.subagent_handoff.parked
            && !runtime.subagent_handoff.reports.is_empty()
            && !runtime.has_pending_report_steer()
            && self
                .state
                .sessions
                .iter()
                .find(|s| s.id == session_id)
                .is_some_and(|session| !self.awaiting_subagent_reports(session))
            && let Some(session) = self.state.session_mut(session_id)
        {
            runtime.resume_subagent_wait(session, None);
        }
        true
    }
}

/// Foreground output is stronger evidence of a started provider turn than a
/// replayed lifecycle cursor. Repair both pieces of transient state here so a
/// runtime attachment that missed `TurnStarted` cannot leave Cmd-Enter
/// permanently falling back to the follow-up queue while output is visible.
pub(super) fn session_accepts_turn_output(session: &mut AgentSession) -> bool {
    if session.active_turn_id().is_none() || !session.status.is_busy() {
        return false;
    }
    session.mark_active_turn_provider_started();
    if session.status == SessionStatus::Connecting {
        session.status = SessionStatus::Working;
    }
    true
}

/// A completed edit or shell command is the earliest provider-neutral point at
/// which its filesystem effects are stable enough to re-read. The actual Git
/// work remains behind the branch cache's background fetch.
pub(super) fn should_refresh_branch_after_activity(
    kind: crate::model::ActivityKind,
    complete: bool,
) -> bool {
    complete
        && matches!(
            kind,
            crate::model::ActivityKind::Command | crate::model::ActivityKind::FileChange
        )
}

/// Extension notices and status lines are for a session someone is watching:
/// never a side chat, subagent, group member (all `is_child`), or automation.
pub(super) fn session_shows_extension_ui(session: &AgentSession) -> bool {
    !session.is_child() && !session.is_automation()
}

/// Most status lines one runtime keeps; further keys are dropped until one
/// clears.
const MAX_EXTENSION_STATUS_KEYS: usize = 8;

/// Set, replace, or (`None`) clear an extension's keyed status line.
pub(super) fn apply_extension_status(
    status: &mut Vec<(String, String)>,
    key: String,
    text: Option<String>,
) {
    match text {
        Some(text) => {
            if let Some(entry) = status.iter_mut().find(|(existing, _)| *existing == key) {
                entry.1 = text;
            } else if status.len() < MAX_EXTENSION_STATUS_KEYS {
                status.push((key, text));
            }
        }
        None => status.retain(|(existing, _)| *existing != key),
    }
}

/// A notice row for an extension's message: the first line heads it, the
/// rest is its detail.
pub(super) fn extension_notice_activity(level: NoticeLevel, message: &str) -> ActivityItem {
    let (title, detail) = match message.split_once('\n') {
        Some((title, detail)) => (title.trim(), Some(detail.trim())),
        None => (message.trim(), None),
    };
    let mut item = ActivityItem::new(
        Some(format!("extension-notice-{}", Uuid::new_v4())),
        ActivityKind::Notice,
        title.to_owned(),
        detail
            .filter(|detail| !detail.is_empty())
            .map(str::to_owned),
        true,
    );
    item.failed = level == NoticeLevel::Error;
    item.notice_level = Some(level);
    item
}

/// Whether the transcript already ends on this very notice, as when an
/// extension repeats its startup message each time the session resumes.
fn repeats_last_notice(session: &AgentSession, item: &ActivityItem) -> bool {
    session.transcript_blocks.last().is_some_and(|block| {
        block.after_message == session.messages.len()
            && block.activities.last().is_some_and(|last| {
                last.kind == ActivityKind::Notice
                    && last.notice_level == item.notice_level
                    && last.title == item.title
                    && last.detail == item.detail
            })
    })
}

pub(super) fn push_transcript_activity(
    session: &mut AgentSession,
    item: ActivityItem,
    continuing_work: bool,
) {
    let after_message = session.messages.len();
    let turn_id = session.active_turn_id();
    // Ordinary work shares a block, and so do subagent calls the model made
    // together: they run in parallel and read as one group. Other standalone
    // content keeps a block of its own.
    let shares_block = |activity: &ActivityItem| {
        (!activity.is_standalone() && !item.is_standalone())
            || (activity.is_subagent() && item.is_subagent())
    };
    if continuing_work
        && let Some(block) = session.transcript_blocks.last_mut()
        && block.after_message == after_message
        && block.turn_id == turn_id
        && block.activities.iter().all(shares_block)
    {
        block.activities.push(item);
    } else {
        session.transcript_blocks.push(TranscriptBlock {
            after_message,
            turn_id,
            activities: vec![item],
        });
    }
}

pub(super) fn stream_delta_kind(event: &DriverEvent) -> Option<StreamDeltaKind> {
    match event {
        DriverEvent::TextDelta(_) => Some(StreamDeltaKind::Text),
        DriverEvent::ReasoningDelta(_) => Some(StreamDeltaKind::Reasoning),
        DriverEvent::ReasoningBlockDelta { .. } => Some(StreamDeltaKind::ReasoningBlock),
        _ => None,
    }
}

pub(super) fn stream_delta_text(event: &DriverEvent, kind: StreamDeltaKind) -> Option<&str> {
    match (kind, event) {
        (StreamDeltaKind::Text, DriverEvent::TextDelta(text))
        | (StreamDeltaKind::Reasoning, DriverEvent::ReasoningDelta(text)) => Some(text),
        (StreamDeltaKind::ReasoningBlock, DriverEvent::ReasoningBlockDelta { delta, .. }) => {
            Some(delta)
        }
        _ => None,
    }
}

pub(super) fn compact_driver_error(error: &str) -> String {
    const MAX_LINES: usize = 6;
    const MAX_CHARS: usize = 800;

    let lines = error.lines().collect::<Vec<_>>();
    let mut compact = lines
        .iter()
        .take(MAX_LINES)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    if lines.len() > MAX_LINES {
        compact.push_str("\n…");
    }
    if compact.chars().count() > MAX_CHARS {
        compact = compact.chars().take(MAX_CHARS - 1).collect();
        compact.push('…');
    }
    compact
}

/// Coalesce every adjacent delta of one kind while retaining provider order.
/// Runtime cursors are acknowledgements rather than visible boundaries, so the
/// newest cursor follows the combined delta. The full text enters layout in
/// this pass; Markdown's paint-only veil provides the progressive dissolve.
pub(super) fn pop_stream_batch(
    events: &mut VecDeque<DriverEvent>,
    kind: StreamDeltaKind,
) -> Option<DriverEvent> {
    let mut chunk = String::new();
    let mut latest_cursor = None;
    let reasoning_id = match events.front() {
        Some(DriverEvent::ReasoningBlockDelta { id, .. }) => Some(id.clone()),
        _ => None,
    };
    loop {
        match events.front() {
            Some(DriverEvent::RuntimeEventCursorAdvanced(_)) => {
                latest_cursor = events.pop_front();
            }
            Some(event)
                if stream_delta_text(event, kind).is_some()
                    && match event {
                        DriverEvent::ReasoningBlockDelta { id, .. } => {
                            reasoning_id.as_ref() == Some(id)
                        }
                        _ => true,
                    } =>
            {
                let event = events.pop_front()?;
                match (kind, event) {
                    (StreamDeltaKind::Text, DriverEvent::TextDelta(text))
                    | (StreamDeltaKind::Reasoning, DriverEvent::ReasoningDelta(text)) => {
                        chunk.push_str(&text);
                    }
                    (
                        StreamDeltaKind::ReasoningBlock,
                        DriverEvent::ReasoningBlockDelta { delta, .. },
                    ) => {
                        chunk.push_str(&delta);
                    }
                    _ => unreachable!("the stream kind was checked before removing the event"),
                }
            }
            _ => break,
        }
    }
    if let Some(cursor) = latest_cursor {
        events.push_front(cursor);
    }
    match kind {
        StreamDeltaKind::Text => Some(DriverEvent::TextDelta(chunk)),
        StreamDeltaKind::Reasoning => Some(DriverEvent::ReasoningDelta(chunk)),
        StreamDeltaKind::ReasoningBlock => Some(DriverEvent::ReasoningBlockDelta {
            id: reasoning_id?,
            delta: chunk,
        }),
    }
}

pub(super) fn append_text_delta_to_session(
    sessions: &mut [AgentSession],
    session_id: Uuid,
    continuing: bool,
    delta: String,
) {
    let Some(session) = sessions.iter_mut().find(|session| session.id == session_id) else {
        return;
    };
    // Whitespace alone has nothing to show. Starting a message for it leaves a
    // blank transcript row; providers that separate tool calls with `"\n\n"`
    // text blocks would stack one between every pair of activity groups.
    if !continuing && delta.trim().is_empty() {
        return;
    }
    if !continuing {
        for message in &mut session.messages {
            if message.role == MessageRole::Assistant && message.streaming {
                message.streaming = false;
            }
        }
    }
    let existing = continuing.then(|| {
        session
            .messages
            .iter_mut()
            .rev()
            .find(|message| message.role == MessageRole::Assistant && message.streaming)
    });
    if let Some(Some(message)) = existing {
        message.content.push_str(&delta);
    } else {
        let mut message = session
            .active_turn_id()
            .map(|turn_id| Message::new_for_turn(MessageRole::Assistant, delta.clone(), turn_id))
            .unwrap_or_else(|| Message::new(MessageRole::Assistant, delta));
        message.streaming = true;
        session.messages.push(message);
    }
    session.updated_at = unix_time();
}

pub(super) fn finish_session_messages(session: &mut AgentSession) {
    for message in &mut session.messages {
        if message.role == MessageRole::Assistant {
            message.streaming = false;
        }
    }
}

pub(super) fn finish_session_activities(session: &mut AgentSession, now: u64) {
    session.interrupt_compactions(now);
    for block in &mut session.transcript_blocks {
        for activity in &mut block.activities {
            if !activity.complete
                && activity.source_id.is_some()
                && let Some(reasoning) = activity.reasoning.as_mut()
            {
                reasoning.finished_at_ms = now.max(reasoning.started_at_ms);
            }
            activity.complete = true;
        }
    }
}

pub(super) fn complete_session_reasoning(session: &mut AgentSession) {
    if let Some(activity) = session
        .transcript_blocks
        .iter_mut()
        .rev()
        .flat_map(|block| block.activities.iter_mut().rev())
        .find(|activity| {
            activity.reasoning.is_some() && activity.source_id.is_none() && !activity.complete
        })
    {
        activity.complete = true;
        session.updated_at = unix_time();
    }
}

fn reasoning_activity_mut<'a>(
    session: &'a mut AgentSession,
    id: &str,
) -> Option<&'a mut ActivityItem> {
    session
        .transcript_blocks
        .iter_mut()
        .rev()
        .flat_map(|block| block.activities.iter_mut().rev())
        .find(|activity| activity.reasoning.is_some() && activity.source_id.as_deref() == Some(id))
}

pub(super) fn start_session_reasoning(
    session: &mut AgentSession,
    previous_phase: Option<StreamPhase>,
    id: String,
    now: u64,
) {
    if reasoning_activity_mut(session, &id).is_some() {
        return;
    }
    finish_session_messages(session);
    complete_session_reasoning(session);
    let mut activity = ActivityItem::from_reasoning(
        ReasoningBlock {
            content: String::new(),
            started_at_ms: now,
            finished_at_ms: now,
        },
        false,
    );
    activity.source_id = Some(id);
    push_transcript_activity(
        session,
        activity,
        matches!(
            previous_phase,
            Some(StreamPhase::Reasoning | StreamPhase::Activity)
        ),
    );
    session.updated_at = unix_time();
}

pub(super) fn append_session_reasoning_block(
    session: &mut AgentSession,
    previous_phase: Option<StreamPhase>,
    id: String,
    delta: String,
    now: u64,
) {
    start_session_reasoning(session, previous_phase, id.clone(), 0);
    if let Some(activity) = reasoning_activity_mut(session, &id)
        && !activity.complete
        && let Some(reasoning) = activity.reasoning.as_mut()
    {
        reasoning.content.push_str(&delta);
        reasoning.finished_at_ms = now;
        session.updated_at = unix_time();
    }
}

pub(super) fn finish_session_reasoning_block(
    session: &mut AgentSession,
    previous_phase: Option<StreamPhase>,
    id: String,
    content: Option<String>,
    now: u64,
) {
    start_session_reasoning(session, previous_phase, id.clone(), 0);
    if let Some(activity) = reasoning_activity_mut(session, &id)
        && let Some(reasoning) = activity.reasoning.as_mut()
    {
        if let Some(content) = content {
            reasoning.content = content;
        }
        if !activity.complete {
            reasoning.finished_at_ms = now.max(reasoning.started_at_ms);
        }
        activity.complete = true;
        session.updated_at = unix_time();
    }
}

/// Main and delegated streams share phase boundaries and activity grouping.
pub(super) fn append_session_reasoning(
    session: &mut AgentSession,
    previous_phase: Option<StreamPhase>,
    delta: String,
    now: u64,
) -> bool {
    let continuing = previous_phase == Some(StreamPhase::Reasoning);
    if !continuing && delta.trim().is_empty() {
        return false;
    }
    if !continuing {
        finish_session_messages(session);
    }
    if continuing
        && let Some(reasoning) = session
            .transcript_blocks
            .last_mut()
            .and_then(|block| block.activities.last_mut())
            .filter(|activity| activity.source_id.is_none() && !activity.complete)
            .and_then(|activity| activity.reasoning.as_mut())
    {
        reasoning.content.push_str(&delta);
        reasoning.finished_at_ms = now;
    } else {
        push_transcript_activity(
            session,
            ActivityItem::from_reasoning(
                ReasoningBlock {
                    content: delta,
                    started_at_ms: now,
                    finished_at_ms: now,
                },
                false,
            ),
            matches!(
                previous_phase,
                Some(StreamPhase::Reasoning | StreamPhase::Activity)
            ),
        );
    }
    session.updated_at = unix_time();
    true
}

/// Whether `item` is a provider's next report on `activity`.
pub(super) fn is_same_activity(activity: &ActivityItem, item: &ActivityItem) -> bool {
    match &item.source_id {
        Some(id) => activity.source_id.as_ref() == Some(id),
        None => activity.title == item.title && !activity.complete,
    }
}

/// Updates `activity` with a later report, which may leave out what an earlier
/// one said.
pub(super) fn merge_activity(activity: &mut ActivityItem, item: ActivityItem) {
    let has_arguments = item.arguments.is_some();
    if item.compaction.is_some() {
        activity.compaction = item.compaction.clone();
    }
    activity.kind = item.kind;
    activity.title = item.title;
    if item.complete && !activity.complete && activity.finished_at_ms == 0 {
        activity.finished_at_ms = item.finished_at_ms;
    }
    activity.complete = item.complete;
    activity.failed = item.failed;
    if item.tool_name.is_some() {
        activity.tool_name = item.tool_name;
    }
    if item.skill_name.is_some() {
        activity.skill_name = item.skill_name;
    }
    if item.mcp_server.is_some() {
        activity.mcp_server = item.mcp_server;
    }
    if item.detail.is_some() {
        activity.detail = item.detail;
    }
    if item.arguments.is_some() {
        activity.arguments = item.arguments;
    }
    if item.output.is_some() {
        activity.output = item.output;
    }
    if !item.image_urls.is_empty() {
        activity.image_urls = item.image_urls;
    }
    if !item.file_changes.is_empty() {
        activity.file_changes = item.file_changes;
    }
    if item.display_target.is_some() && (activity.display_target.is_none() || has_arguments) {
        activity.display_target = item.display_target;
    }
    if item.display_description.is_some()
        && (activity.display_description.is_none() || has_arguments)
    {
        activity.display_description = item.display_description;
    }
    if item.reasoning.is_some() {
        activity.reasoning = item.reasoning;
    }
    if !item.plan_steps.is_empty() {
        activity.plan_steps = item.plan_steps;
    }
}

/// Merge provider snapshots without moving their original ordered row.
pub(super) fn update_session_activity(
    session: &mut AgentSession,
    previous_phase: Option<StreamPhase>,
    item: ActivityItem,
) -> (Uuid, bool) {
    for block in session.transcript_blocks.iter_mut().rev() {
        if let Some(activity) = block
            .activities
            .iter_mut()
            .rev()
            .find(|activity| is_same_activity(activity, &item))
        {
            merge_activity(activity, item);
            session.updated_at = unix_time();
            return (activity.id, false);
        }
    }
    // Updating an earlier tool is background progress, not a new transcript
    // boundary. Only a newly inserted activity can close legacy prose/thought.
    if previous_phase == Some(StreamPhase::Text) {
        finish_session_messages(session);
    }
    if previous_phase == Some(StreamPhase::Reasoning) {
        complete_session_reasoning(session);
    }
    let id = item.id;
    push_transcript_activity(
        session,
        item,
        matches!(
            previous_phase,
            Some(StreamPhase::Reasoning | StreamPhase::Activity)
        ),
    );
    session.updated_at = unix_time();
    (id, true)
}

pub(super) fn resolve_pending_request(
    pending_approvals: &mut VecDeque<PendingApproval>,
    pending_user_input: &mut Option<PendingUserInput>,
    blocking_plan: bool,
    session: Option<&mut AgentSession>,
    request_id: &str,
) -> (bool, bool) {
    let mut cleared = false;
    let mut cleared_user_input = false;
    if let Some(pos) = pending_approvals.iter().position(|approval| {
        matches!(&approval.kind, PendingApprovalKind::Provider(p) if p.request_id == request_id)
    }) {
        pending_approvals.remove(pos);
        cleared = true;
    }
    if pending_user_input
        .as_ref()
        .is_some_and(|input| input.request_id == request_id && input.delivery.is_blocking())
    {
        *pending_user_input = None;
        cleared = true;
        cleared_user_input = true;
    }
    let mut status_changed = false;
    if cleared
        && pending_approvals.is_empty()
        && pending_user_input.is_none()
        && !blocking_plan
        && let Some(session) = session
        && session.status == SessionStatus::Waiting
    {
        session.status = if session.active_turn_id().is_some() {
            SessionStatus::Working
        } else {
            SessionStatus::Idle
        };
        status_changed = true;
    }
    (cleared_user_input, status_changed)
}

#[cfg(test)]
mod extension_ui_tests {
    use super::*;

    #[test]
    fn status_keys_replace_in_place_clear_and_stay_bounded() {
        let mut status = Vec::new();
        apply_extension_status(&mut status, "a".into(), Some("one".into()));
        apply_extension_status(&mut status, "b".into(), Some("two".into()));
        apply_extension_status(&mut status, "a".into(), Some("uno".into()));
        assert_eq!(
            status,
            vec![
                ("a".to_owned(), "uno".to_owned()),
                ("b".to_owned(), "two".to_owned())
            ]
        );
        apply_extension_status(&mut status, "a".into(), None);
        assert_eq!(status, vec![("b".to_owned(), "two".to_owned())]);
        for index in 0..MAX_EXTENSION_STATUS_KEYS * 2 {
            apply_extension_status(&mut status, format!("k{index}"), Some("x".into()));
        }
        assert_eq!(status.len(), MAX_EXTENSION_STATUS_KEYS);
    }

    #[test]
    fn notices_carry_their_level_and_a_repeat_is_recognized() {
        let item =
            extension_notice_activity(NoticeLevel::Info, "updated to 2.0\n- faster\n- smaller");
        assert_eq!(item.kind, ActivityKind::Notice);
        assert_eq!(item.title, "updated to 2.0");
        assert_eq!(item.detail.as_deref(), Some("- faster\n- smaller"));
        assert_eq!(item.notice_level, Some(NoticeLevel::Info));
        assert!(!item.failed);
        assert!(extension_notice_activity(NoticeLevel::Error, "boom").failed);

        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        assert!(!repeats_last_notice(&session, &item));
        push_transcript_activity(&mut session, item.clone(), false);
        let again =
            extension_notice_activity(NoticeLevel::Info, "updated to 2.0\n- faster\n- smaller");
        assert!(repeats_last_notice(&session, &again));
        // Once the conversation moves on, the same notice is news again.
        session.push_message(MessageRole::User, "next");
        assert!(!repeats_last_notice(&session, &again));
    }

    #[test]
    fn an_ordinary_task_shows_extension_ui() {
        let session = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        assert!(session_shows_extension_ui(&session));
    }
}
