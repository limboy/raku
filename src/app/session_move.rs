//! Moving a task, with everything branched off it, to another project.

use super::*;

/// Whether `session` may move to `target` at all, before asking if it is idle.
///
/// A child follows the task it branched off, so it never moves by itself.
fn can_move_to(
    session: &AgentSession,
    target: &Project,
    removed_project_ids: &HashSet<Uuid>,
) -> bool {
    session.is_listed_task()
        && session.project_id != target.id
        && !target.is_projectless()
        && !removed_project_ids.contains(&target.id)
}

/// Points a session at another project and returns the worktree it leaves.
///
/// A worktree belongs to the old project's repository, so the task continues
/// in the new project's own checkout. The worktree itself stays on disk.
pub(super) fn enter_project(session: &mut AgentSession, project_id: Uuid) -> Option<PathBuf> {
    session.project_id = project_id;
    // Reported for the old directory; the next handshake sends a fresh list.
    session.available_commands.clear();
    match std::mem::take(&mut session.workspace) {
        SessionWorkspace::Worktree { path, .. } => Some(path),
        SessionWorkspace::Local | SessionWorkspace::NewWorktree { .. } => None,
    }
}

/// Moves a session here and now.
///
/// `updated_at` always advances past the old value. It is what tells a copy
/// from before the move apart from one after it, even within one second or
/// when the clock has gone backwards.
fn reassign_project(session: &mut AgentSession, project_id: Uuid, now: u64) -> Option<PathBuf> {
    session.updated_at = now.max(session.updated_at.saturating_add(1));
    enter_project(session, project_id)
}

/// Whether `local` was moved after the daemon produced `stored`.
pub(super) fn is_newer_move(local: &AgentSession, stored: &AgentSession) -> bool {
    local.project_id != stored.project_id && local.updated_at > stored.updated_at
}

/// Carries a move made here over to a copy the daemon produced before it.
pub(super) fn keep_newer_move(local: &AgentSession, stored: &mut AgentSession) {
    if is_newer_move(local, stored) {
        enter_project(stored, local.project_id);
        stored.updated_at = local.updated_at;
    }
}

/// What to tell the user once a move has been decided.
pub(super) enum MoveNotice {
    Moved(String),
    Refused(String),
}

impl Raku {
    /// The task and every side chat, subagent, and group member under it.
    fn session_family(&self, session_id: Uuid) -> Vec<Uuid> {
        std::iter::once(session_id)
            .chain(self.subagent_ids_for(session_id))
            .chain(self.side_chat_ids_for(session_id))
            .chain(self.group_member_ids_for(session_id))
            .collect()
    }

    /// Whether anything still runs in, or is about to touch, the directory the
    /// session works in now.
    fn session_is_settling(&self, session_id: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .any(|session| session.id == session_id && session.is_busy())
            || self.submission_preparations.contains(&session_id)
            || self.goal_runtime_starts.contains(&session_id)
            || self.pending_goal_operations.contains_key(&session_id)
            || self.pending_compactions.contains_key(&session_id)
            || self.response_fork_preparations.contains_key(&session_id)
            // Either would replace the moved session with the daemon's copy
            // from before the move.
            || self.runtime_attach_pending.contains(&session_id)
            || self.session_hydrations.contains(&session_id)
            || self.ending_checkpoint_pending(session_id)
            || self.session_has_live_background_work(session_id)
            || self
                .group_chat
                .active_round_ids()
                .any(|group_id| group_id == session_id)
    }

    pub(super) fn move_session_to_project(
        &mut self,
        session_id: Uuid,
        project_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        if let Some(notice) = self.relocate_session(session_id, project_id, cx) {
            self.show_move_notice(notice, cx);
        }
    }

    pub(super) fn show_move_notice(&mut self, notice: MoveNotice, cx: &mut Context<Self>) {
        match notice {
            MoveNotice::Moved(message) => self.show_success_toast(message),
            MoveNotice::Refused(message) => self.show_toast(message),
        }
        cx.notify();
    }

    /// Moves an idle task to another project. Its conversation continues
    /// there: the next prompt resumes the provider in the new directory.
    ///
    /// Files stay where they are, and so do the checkpoints of earlier turns,
    /// which are refs in the old project's repository.
    ///
    /// Returns the notice instead of showing it, because opening a session
    /// hides the current toast. `None` means nothing happened yet: the move is
    /// not possible, or waits for the session to load.
    pub(super) fn relocate_session(
        &mut self,
        session_id: Uuid,
        project_id: Uuid,
        cx: &mut Context<Self>,
    ) -> Option<MoveNotice> {
        let session = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)?;
        let movable = self
            .state
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .is_some_and(|target| can_move_to(session, target, &self.state.removed_project_ids));
        if !movable {
            return None;
        }
        let source_project_id = session.project_id;
        // A session that was never opened knows neither its worktree nor
        // whether another client just started a turn in it.
        if !session.detail_loaded {
            self.pending_session_move = Some((session_id, project_id));
            self.ensure_session_loaded(session_id, cx);
            return None;
        }
        // A scheduled run and its subagents do not hold a move up; they end
        // with it, once nothing else refuses it.
        let run_subagents = self.run_subagents(session_id);
        let family = self
            .session_family(session_id)
            .into_iter()
            .filter(|id| !run_subagents.contains(id))
            .collect::<Vec<_>>();
        if family.iter().any(|id| self.session_is_settling(*id)) {
            return Some(MoveNotice::Refused(tr!("session.move_busy")));
        }
        let selected = self.state.selected_session == Some(session_id);
        // An editor saves to its path inside the session's project, so an
        // unsaved edit would land on the new project's file of that name.
        if self
            .right_panel
            .read(cx)
            .has_unsaved_files(session_id, selected)
        {
            return Some(MoveNotice::Refused(tr!("session.move_unsaved_files")));
        }
        self.cancel_automation_run(session_id, cx);
        for id in run_subagents {
            self.remove_side_chat(id, cx);
        }
        // The daemon also ends any runtime left in the old directory that this
        // app never attached to, once it saves the move.
        let now = unix_time();
        let mut left_worktree = None;
        for id in &family {
            self.reset_session_runtime(*id);
            if let Some(session) = self.state.session_mut(*id) {
                let worktree = reassign_project(session, project_id, now);
                if *id == session_id {
                    left_worktree = worktree;
                    // It describes what the task found in the old project.
                    if let Some(automation) = session.automation.as_mut() {
                        automation.last_snapshot = None;
                    }
                }
            }
        }
        self.drop_unused_projectless_project(source_project_id, cx);

        if selected {
            self.state.selected_project = Some(project_id);
            self.finished_project_ids.remove(&project_id);
        }
        self.invalidate_checkpoint_refs();
        if selected {
            self.invalidate_workspace_queries(cx);
            self.refresh_selected_branch_snapshot(cx);
            self.reload_clean_right_panel_file_editors(cx);
            self.ensure_right_panel_terminals(cx);
            self.refresh_composer_sources(cx);
            self.reset_visible_state();
            self.reset_transcript_rows(self.transcript_row_count());
            self.reveal_sidebar_session(session_id);
        }
        self.save();

        let project = self
            .state
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .map(Project::display_name)
            .unwrap_or_default();
        cx.notify();
        Some(MoveNotice::Moved(match left_worktree {
            Some(path) => tr!(
                "session.moved_from_worktree",
                project = project,
                path = path.display()
            ),
            None => tr!("session.moved_to_project", project = project),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started_session(project_id: Uuid) -> AgentSession {
        let mut session = AgentSession::new(project_id, ProviderKind::Claude);
        session.begin_turn("hello");
        session
    }

    #[test]
    fn only_started_tasks_move_and_only_to_another_listed_project() {
        let source = Project::from_path(PathBuf::from("/tmp/source"));
        let target = Project::from_path(PathBuf::from("/tmp/target"));
        let none = HashSet::new();
        let session = started_session(source.id);

        assert!(can_move_to(&session, &target, &none));
        assert!(!can_move_to(&session, &source, &none));
        assert!(!can_move_to(&session, &target, &HashSet::from([target.id])));
        let mut draft = AgentSession::new(source.id, ProviderKind::Claude);
        assert!(!can_move_to(&draft, &target, &none));
        // A scheduled task counts as started before its first run.
        draft.automation = Some(crate::model::SessionAutomation::new(
            "Fetch new articles".into(),
            Default::default(),
            Default::default(),
            ProviderKind::Claude,
            None,
            None,
            Default::default(),
            1,
        ));
        assert!(can_move_to(&draft, &target, &none));
    }

    #[test]
    fn moving_leaves_the_old_worktree_and_keeps_the_conversation() {
        let mut session = started_session(Uuid::new_v4());
        session.provider_cursor = Some(crate::model::ProviderResumeCursor::from_session_id(
            ProviderKind::Claude,
            "native".into(),
        ));
        let worktree = PathBuf::from("/tmp/worktree");
        session.workspace = SessionWorkspace::Worktree {
            path: worktree.clone(),
            branch: "raku/task".into(),
        };
        let target = Uuid::new_v4();
        session.updated_at = 40;
        let messages = session.messages.len();

        assert_eq!(reassign_project(&mut session, target, 42), Some(worktree));
        assert_eq!(session.project_id, target);
        assert_eq!(session.updated_at, 42);
        assert!(session.workspace.is_local());
        assert_eq!(session.messages.len(), messages);
        assert!(session.provider_cursor.is_some());

        assert_eq!(reassign_project(&mut session, Uuid::new_v4(), 10), None);
        assert_eq!(session.updated_at, 43, "a slow clock still moves forward");
    }

    #[test]
    fn a_daemon_copy_from_before_the_move_does_not_undo_it() {
        let mut stored = started_session(Uuid::new_v4());
        stored.updated_at = 42;
        stored.workspace = SessionWorkspace::Worktree {
            path: PathBuf::from("/tmp/worktree"),
            branch: "raku/task".into(),
        };
        let mut local = stored.clone();
        let target = Uuid::new_v4();
        reassign_project(&mut local, target, 42);

        assert!(is_newer_move(&local, &stored));
        keep_newer_move(&local, &mut stored);
        assert_eq!(stored.project_id, target);
        assert!(stored.workspace.is_local());

        // A later move recorded by the daemon wins over the local copy.
        let elsewhere = Uuid::new_v4();
        reassign_project(&mut stored, elsewhere, 50);
        assert!(!is_newer_move(&local, &stored));
        keep_newer_move(&local, &mut stored);
        assert_eq!(stored.project_id, elsewhere);
    }
}
