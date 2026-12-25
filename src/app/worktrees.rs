//! Choosing where a task runs: the project's own checkout, a new worktree, or
//! one of the repository's existing worktrees.

use super::*;
use crate::worktree::WorktreeEntry;

const WORKSPACE_MENU_ID: &str = "workspace-worktree";
/// Beyond this many existing worktrees the menu scrolls.
const MAX_STATIC_WORKTREES: usize = 8;

/// Whether the task's directory is still an open question. A planned worktree
/// that could not be created leaves its task started but not yet running
/// anywhere, and that stays true after another directory is picked for it.
fn workspace_is_undecided(session: &AgentSession) -> bool {
    !session.is_child()
        && (session.is_task_draft()
            || matches!(session.workspace, SessionWorkspace::NewWorktree { .. })
            || only_failed_to_get_a_worktree(session))
}

/// Whether every turn so far ended in [`record_worktree_failure`]. Any other
/// failed start has already snapshotted its directory, and a retry would
/// restore that snapshot into whichever checkout was picked since.
fn only_failed_to_get_a_worktree(session: &AgentSession) -> bool {
    session.provider_cursor.is_none()
        && !session.is_group()
        && !session.turns.is_empty()
        && session.turns.iter().all(|turn| {
            turn.status == TurnStatus::Failed
                && !turn.provider_turn_started
                && turn
                    .checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| checkpoint.status == CheckpointStatus::Unavailable)
        })
}

/// Explain in the running turn that its worktree could not be created. The
/// caller then finishes the turn.
///
/// Nothing ran, so there are no files to compare or restore. Saying so, rather
/// than leaving the snapshot missing, is what lets the prompt be retried.
pub(super) fn record_worktree_failure(session: &mut AgentSession, error: &anyhow::Error) {
    session.status = SessionStatus::Failed;
    session.push_error_message(
        tr!("errors.create_worktree_headline"),
        Some(format!("{error:#}")),
    );
    let session_id = session.id;
    if let Some(turn) = session.turns.last_mut() {
        turn.checkpoint = Some(Checkpoint {
            turn_count: turn.turn_count,
            git_ref: checkpoint::checkpoint_ref(session_id, turn.turn_count),
            status: CheckpointStatus::Unavailable,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            created_at: unix_time(),
        });
    }
}

/// Whether unsaved edits stand in the way of choosing `next`. They belong to
/// the checkout the panel shows now, so they are settled before it shows
/// another one. A planned worktree still shows the project's own checkout.
fn unsaved_files_block(current: &SessionWorkspace, next: &SessionWorkspace, unsaved: bool) -> bool {
    unsaved && current.path() != next.path()
}

/// The branch chip's label: what the task's checkout is on, or for a planned
/// worktree, what it will start from. A checkout without a branch shows its
/// commit, and the recorded branch only stands in for one that is unknown.
pub(super) fn workspace_branch_label(
    workspace: &SessionWorkspace,
    snapshot: &BranchSnapshot,
) -> Option<String> {
    let checked_out = snapshot.display_branch();
    match workspace {
        SessionWorkspace::Local => checked_out,
        SessionWorkspace::NewWorktree { base_branch } => base_branch
            .as_deref()
            .or(snapshot.default_branch.as_deref())
            .or(checked_out),
        SessionWorkspace::Worktree { branch, .. } => checked_out.or(Some(branch)),
    }
    .map(str::to_owned)
}

impl Raku {
    fn can_choose_workspace(&self, session: &AgentSession) -> bool {
        workspace_is_undecided(session)
            && !session.is_busy()
            // A goal starts the provider before the first prompt.
            && !self.runtimes.contains_key(&session.id)
            && !self.submission_preparations.contains(&session.id)
            && !self.goal_runtime_starts.contains(&session.id)
    }

    /// The project's other checkouts, starting one background listing on a
    /// miss. `None` means the project is not in a Git repository, or that is
    /// not known yet. The last listing stays drawable during a refresh, which
    /// also keeps the open menu's trigger in place.
    fn project_worktrees(
        &mut self,
        project_path: &Path,
        cx: &mut Context<Self>,
    ) -> Option<Rc<[WorktreeEntry]>> {
        let project_path = project_path.to_path_buf();
        let last_known = self
            .visible_worktrees
            .as_ref()
            .filter(|(path, _)| path == &project_path)
            .map(|(_, worktrees)| worktrees.clone());
        let token = match self.worktree_lists.read(&project_path) {
            Query::Ready(result) => {
                let Ok(worktrees) = result.as_ref() else {
                    return last_known;
                };
                self.visible_worktrees =
                    worktrees.clone().map(|worktrees| (project_path, worktrees));
                return worktrees.clone();
            }
            Query::Pending => return last_known,
            Query::Missing(token) => token,
        };
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace
                        .request(raku_client::WorkspaceOperation::ListWorktrees { project_path })
                    {
                        Ok(raku_client::WorkspaceResult::Worktrees { worktrees }) => Ok(worktrees),
                        Ok(_) => Err("the daemon returned an invalid worktree response".to_owned()),
                        Err(error) => Err(error.to_string()),
                    }
                })
                .await
                .map(|worktrees| worktrees.map(Rc::from));
            let _ = raku.update(cx, |raku, cx| {
                if raku.worktree_lists.fulfill(token, result) {
                    cx.notify();
                }
            });
        })
        .detach();
        last_known
    }

    /// Drops the selected project's listing. The next frame that shows the
    /// workspace choice fetches it again.
    pub(super) fn invalidate_selected_worktrees(&mut self) {
        if let Some(path) = self.selected_project().map(|project| project.path.clone()) {
            self.worktree_lists.invalidate(&path);
        }
    }

    fn select_workspace(&mut self, workspace: SessionWorkspace, cx: &mut Context<Self>) {
        let Some(session) = self.selected_session() else {
            return;
        };
        if session.workspace == workspace || !self.can_choose_workspace(session) {
            return;
        }
        let (session_id, project_id) = (session.id, session.project_id);
        let directory_changes = session.workspace.path() != workspace.path();
        let unsaved = self
            .right_panel
            .read(cx)
            .has_unsaved_files(session_id, true);
        if unsaved_files_block(&session.workspace, &workspace, unsaved) {
            self.show_toast(tr!("workspace.unsaved_files"));
            cx.notify();
            return;
        }
        self.state.remember_workspace_choice(project_id, &workspace);
        if let Some(session) = self.state.session_mut(session_id) {
            session.workspace = workspace;
        }
        if directory_changes {
            self.invalidate_workspace_queries(cx);
            self.reload_clean_right_panel_file_editors(cx);
            self.ensure_right_panel_terminals(cx);
        }
        self.save();
        cx.notify();
    }

    /// The footer's workspace chip, shown until the task has a directory. It
    /// stays available outside a repository when a worktree was planned
    /// there, so that choice can be taken back.
    pub(super) fn render_workspace_selector(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.selected_session()?;
        if !workspace_is_undecided(session) {
            return None;
        }
        let workspace = session.workspace.clone();
        let enabled = self.can_choose_workspace(session);
        let project_path = self
            .selected_project()
            .filter(|project| !project.is_projectless())?
            .path
            .clone();
        let worktrees = self.project_worktrees(&project_path, cx);
        if worktrees.is_none() && workspace.is_local() {
            return None;
        }

        let theme = Theme::current(cx);
        let (chip_icon, label) = match &workspace {
            SessionWorkspace::Local => ("icons/laptop.svg", tr!("workspace.local")),
            SessionWorkspace::NewWorktree { .. } => {
                ("icons/fork.svg", tr!("workspace.new_worktree"))
            }
            SessionWorkspace::Worktree { .. } => ("icons/fork.svg", tr!("workspace.worktree")),
        };
        let weak = cx.entity().downgrade();
        let handle = {
            let weak = weak.clone();
            self.menu_handle_with(WORKSPACE_MENU_ID, cx, move |open, _, cx| {
                if open {
                    let _ = weak.update(cx, |raku, cx| {
                        raku.invalidate_selected_worktrees();
                        cx.notify();
                    });
                }
            })
        };
        let chip = MenuChip::new(WORKSPACE_MENU_ID)
            .icon(chip_icon, theme.text_tertiary)
            .label(label)
            .caret(false)
            .disabled(!enabled)
            .selected(enabled && handle.is_open())
            .max_w(px(180.0));
        if !enabled {
            return Some(chip.into_any_element());
        }

        let in_repository = worktrees.is_some();
        let worktrees = worktrees.unwrap_or_default();
        let scrolls = worktrees.len() > MAX_STATIC_WORKTREES;
        let items = move |_: &mut App| {
            let choice = |label: String, icon: &'static str, target: SessionWorkspace| {
                let weak = weak.clone();
                MenuItem::new(label, move |_, cx| {
                    let _ = weak.update(cx, |raku, cx| {
                        raku.select_workspace(target.clone(), cx);
                    });
                })
                .icon(icon)
            };
            let planned = matches!(workspace, SessionWorkspace::NewWorktree { .. });
            // Choosing the planned worktree again keeps its base branch.
            let new_worktree = if planned {
                workspace.clone()
            } else {
                SessionWorkspace::NewWorktree { base_branch: None }
            };
            let mut items = vec![
                MenuItem::Header(tr!("workspace.work_in").into()),
                choice(
                    tr!("workspace.local"),
                    "icons/laptop.svg",
                    SessionWorkspace::Local,
                )
                .selected(workspace.is_local()),
                choice(
                    tr!("workspace.new_worktree"),
                    "icons/fork.svg",
                    new_worktree,
                )
                .selected(planned)
                .disabled(!in_repository),
            ];
            if !worktrees.is_empty() {
                items.push(MenuItem::Separator);
                items.push(MenuItem::Header(tr!("workspace.existing_worktrees").into()));
                items.extend(worktrees.iter().map(|entry| {
                    choice(
                        entry.label.clone(),
                        "icons/git-branch.svg",
                        SessionWorkspace::Worktree {
                            path: entry.path.clone(),
                            branch: entry.branch.clone(),
                        },
                    )
                    .selected(workspace.path() == Some(entry.path.as_path()))
                }));
            }
            items
        };
        Some(if scrolls {
            crate::ui::menu::scrollable_dropdown_menu(
                chip,
                "workspace-worktree-menu",
                &handle,
                MenuAlign::AboveLeft,
                items,
            )
        } else {
            dropdown_menu(
                chip,
                "workspace-worktree-menu",
                &handle,
                MenuAlign::AboveLeft,
                items,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_keeps_the_directory_it_started_in() {
        let project_id = Uuid::new_v4();
        let mut session = AgentSession::new(project_id, ProviderKind::Claude);
        assert!(workspace_is_undecided(&session));
        session.workspace = SessionWorkspace::Worktree {
            path: "/tmp/worktree".into(),
            branch: "topic".into(),
        };
        assert!(workspace_is_undecided(&session));

        session.begin_turn("hello");
        assert!(!workspace_is_undecided(&session));
        session.workspace = SessionWorkspace::Local;
        assert!(!workspace_is_undecided(&session));
        // Its worktree could not be created, so it has not run anywhere yet.
        session.workspace = SessionWorkspace::NewWorktree { base_branch: None };
        assert!(workspace_is_undecided(&session));
    }

    #[test]
    fn a_failed_worktree_keeps_the_prompt_and_can_be_corrected_more_than_once() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        session.workspace = SessionWorkspace::NewWorktree { base_branch: None };
        session.begin_turn("hello");
        session.status = SessionStatus::Connecting;
        record_worktree_failure(&mut session, &anyhow::anyhow!("fatal: invalid reference"));
        session.finish_active_turn(TurnStatus::Failed);

        assert_eq!(session.status, SessionStatus::Failed);
        assert_eq!(session.messages[0].content, "hello");
        let failure = &session.messages[1];
        assert_eq!(failure.content, tr!("errors.create_worktree_headline"));
        assert_eq!(
            failure.error.as_ref().unwrap().detail.as_deref(),
            Some("fatal: invalid reference")
        );
        // The prompt can be retried without restoring any files.
        assert_eq!(
            MessageEditWorkspace::for_checkpoint(session.turns[0].checkpoint.as_ref(), false),
            Some(MessageEditWorkspace::KeepFiles)
        );

        for workspace in [
            SessionWorkspace::Local,
            SessionWorkspace::Worktree {
                path: "/tmp/worktree".into(),
                branch: "topic".into(),
            },
        ] {
            session.workspace = workspace;
            assert!(workspace_is_undecided(&session));
        }

        // Once a turn reaches the provider there, the directory is settled.
        session.begin_turn("again");
        assert!(!workspace_is_undecided(&session));
        session.mark_active_turn_provider_started();
        session.finish_active_turn(TurnStatus::Failed);
        assert!(!workspace_is_undecided(&session));
    }

    #[test]
    fn a_provider_that_failed_to_start_does_not_reopen_the_choice() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        session.begin_turn("hello");
        session.finish_active_turn(TurnStatus::Failed);
        assert!(!workspace_is_undecided(&session));
        session.turns[0].checkpoint = Some(Checkpoint {
            turn_count: 1,
            git_ref: checkpoint::checkpoint_ref(session.id, 1),
            status: CheckpointStatus::Ready,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            created_at: 0,
        });
        assert!(!workspace_is_undecided(&session));
    }

    #[test]
    fn unsaved_edits_only_block_showing_another_checkout() {
        let local = SessionWorkspace::Local;
        let planned = SessionWorkspace::NewWorktree { base_branch: None };
        let existing = SessionWorkspace::Worktree {
            path: "/tmp/worktree".into(),
            branch: "topic".into(),
        };
        assert!(unsaved_files_block(&local, &existing, true));
        assert!(unsaved_files_block(&existing, &planned, true));
        assert!(!unsaved_files_block(&local, &planned, true));
        assert!(!unsaved_files_block(&local, &existing, false));
    }

    #[test]
    fn a_worktree_without_a_branch_shows_its_current_commit() {
        let mut snapshot = BranchSnapshot {
            repository: "/tmp/worktree".into(),
            current: None,
            detached_head: Some("bbbbbbb".into()),
            default_branch: Some("main".into()),
            branches: Vec::new(),
            additions: 0,
            deletions: 0,
            branch_additions: 0,
            branch_deletions: 0,
        };
        let worktree = SessionWorkspace::Worktree {
            path: "/tmp/worktree".into(),
            branch: "aaaaaaa".into(),
        };
        let label = |workspace: &SessionWorkspace, snapshot: &BranchSnapshot| {
            workspace_branch_label(workspace, snapshot).unwrap()
        };
        assert_eq!(label(&worktree, &snapshot), "bbbbbbb");
        assert_eq!(
            label(
                &SessionWorkspace::NewWorktree { base_branch: None },
                &snapshot
            ),
            "main"
        );
        snapshot.current = Some("topic".into());
        assert_eq!(label(&worktree, &snapshot), "topic");
        snapshot.current = None;
        snapshot.detached_head = None;
        assert_eq!(label(&worktree, &snapshot), "aaaaaaa");
    }
}
