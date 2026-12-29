//! Confirm a quit that would stop running agents or background commands.
//!
//! The daemon that hosts every provider runtime exits with the desktop
//! process, so quitting ends each live turn and every command it detached.

use super::*;

const MAX_LISTED_QUIT_TASKS: usize = 3;
const MAX_QUIT_TITLE_CHARS: usize = 60;

#[derive(Debug, Eq, PartialEq)]
struct RunningTaskSummary {
    title: String,
    project: String,
}

fn truncate_quit_title(title: &str, max_chars: usize) -> String {
    let mut chars = title.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn collect_running_work_tasks(
    sessions: &[AgentSession],
    projects: &[Project],
    removed_project_ids: &HashSet<Uuid>,
    projectless_root: Option<&Path>,
    has_live_detached_work: impl Fn(Uuid) -> bool,
) -> Vec<RunningTaskSummary> {
    let visible_projects: HashMap<Uuid, String> = projects
        .iter()
        .filter(|project| !removed_project_ids.contains(&project.id))
        .map(|project| {
            let label = if sidebar::sidebar_project_is_projectless(project, projectless_root) {
                tr!("project.no_project_name")
            } else {
                project.display_name()
            };
            (project.id, label)
        })
        .collect();

    let running_owners: HashSet<Uuid> = sessions
        .iter()
        .filter(|session| session.is_busy() || has_live_detached_work(session.id))
        .map(|session| session.parent_session().unwrap_or(session.id))
        .collect();

    let mut owners: Vec<&AgentSession> = sessions
        .iter()
        .filter(|owner| {
            running_owners.contains(&owner.id)
                && owner.is_listed_task()
                && (owner.is_automation() || visible_projects.contains_key(&owner.project_id))
        })
        .collect();
    owners.sort_by(|a, b| {
        (sidebar::sidebar_session_timestamp(b), b.id)
            .cmp(&(sidebar::sidebar_session_timestamp(a), a.id))
    });

    owners
        .into_iter()
        .map(|owner| RunningTaskSummary {
            title: truncate_quit_title(
                &single_line_label(&sidebar::localized_session_title(owner)),
                MAX_QUIT_TITLE_CHARS,
            ),
            project: if owner.is_automation() {
                tr!("automation.title")
            } else {
                visible_projects[&owner.project_id].clone()
            },
        })
        .collect()
}

fn quit_running_detail(tasks: &[RunningTaskSummary]) -> String {
    let mut detail = if tasks.len() == 1 {
        tr!("quit.running_detail_one")
    } else {
        tr!("quit.running_detail_other", count = tasks.len())
    };
    detail.push_str("\n\n");
    for (index, task) in tasks.iter().take(MAX_LISTED_QUIT_TASKS).enumerate() {
        if index > 0 {
            detail.push('\n');
        }
        detail.push_str(&format!("• {} ({})", task.title, task.project));
    }
    if tasks.len() > MAX_LISTED_QUIT_TASKS {
        detail.push('\n');
        detail.push_str(&tr!(
            "quit.running_more",
            count = tasks.len() - MAX_LISTED_QUIT_TASKS
        ));
    }
    detail
}

impl Raku {
    /// Tasks whose agents or detached background commands a quit would stop.
    /// A side chat or subagent counts as the task it belongs to.
    fn running_work_tasks(&self) -> Vec<RunningTaskSummary> {
        collect_running_work_tasks(
            &self.state.sessions,
            &self.state.projects,
            &self.state.removed_project_ids,
            self.navigation.projectless_root.as_deref(),
            |id| self.session_has_live_detached_work(id) || self.is_automation_running(id),
        )
    }

    /// Quit at once when nothing is running; otherwise ask first. The window
    /// comes forward so a hidden one can host the prompt.
    pub(crate) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let running = self.running_work_tasks();
        if running.is_empty() {
            cx.quit();
            return;
        }
        window.activate_window();
        cx.activate(true);
        // A second Quit while the prompt is up leaves the open one to answer.
        if self.quit_prompt_open {
            return;
        }
        self.quit_prompt_open = true;
        let detail = quit_running_detail(&running);
        let receiver = window.prompt(
            gpui::PromptLevel::Warning,
            &tr!("quit.running_title"),
            Some(&detail),
            &[
                gpui::PromptButton::cancel(tr!("common.cancel")),
                gpui::PromptButton::new(tr!("quit.quit_anyway")),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let quit = receiver.await.ok() == Some(1);
            let _ = this.update(cx, |this, cx| {
                this.quit_prompt_open = false;
                if quit {
                    cx.quit();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started_task(project_id: Uuid, title: &str, status: SessionStatus, ts: u64) -> AgentSession {
        let mut session = AgentSession::new(project_id, ProviderKind::Codex);
        session.title = title.to_owned();
        session.push_message(MessageRole::User, "hello");
        session.status = status;
        session.created_at = ts;
        session.last_reply_at = Some(ts);
        session
    }

    #[test]
    fn collect_running_work_tasks_deduplicates_children_and_filters_removed_projects() {
        use crate::model::{GroupMemberOrigin, SideChatOrigin, SubagentOrigin};

        let project = Project::from_path(PathBuf::from("/work/raku"));
        let removed = Project::from_path(PathBuf::from("/work/removed"));
        let projectless = Project::from_path(PathBuf::from("/work/loose/scratch"));
        let projects = [project.clone(), removed.clone(), projectless.clone()];

        let parent = started_task(project.id, "Parent task", SessionStatus::Working, 20);
        let mut side = AgentSession::new(project.id, ProviderKind::Codex);
        side.side_chat = Some(SideChatOrigin {
            parent_session_id: parent.id,
            anchor: None,
        });
        side.status = SessionStatus::Working;

        let mut subagent = AgentSession::new(project.id, ProviderKind::Codex);
        subagent.subagent = Some(SubagentOrigin {
            parent_session_id: parent.id,
            call_id: None,
            agent: "research".into(),
            description: "look up".into(),
            read_only: true,
            background: true,
            delivered: false,
            worked_seconds: None,
            resumed_calls: Vec::new(),
            scheduled_run: None,
        });
        subagent.status = SessionStatus::Working;

        let group = started_task(project.id, "Group task", SessionStatus::Idle, 30);
        let mut member = AgentSession::new(project.id, ProviderKind::Codex);
        member.group_member = Some(GroupMemberOrigin {
            group_session_id: group.id,
            name: "helper".into(),
            read_only: true,
            seen_through: None,
            needs_preamble: false,
        });
        member.status = SessionStatus::Working;

        let idle_with_detached = started_task(projectless.id, "Watcher", SessionStatus::Idle, 40);
        let failed_with_detached =
            started_task(project.id, "Failed proc", SessionStatus::Failed, 50);
        let idle_parent_with_child_detached =
            started_task(project.id, "Child detached", SessionStatus::Idle, 10);
        let mut child_detached = AgentSession::new(project.id, ProviderKind::Codex);
        child_detached.side_chat = Some(SideChatOrigin {
            parent_session_id: idle_parent_with_child_detached.id,
            anchor: None,
        });
        child_detached.status = SessionStatus::Idle;

        let idle_unused = started_task(project.id, "Unused", SessionStatus::Idle, 99);
        let removed_busy = started_task(removed.id, "Removed", SessionStatus::Working, 100);
        let mut orphan_child = AgentSession::new(project.id, ProviderKind::Codex);
        orphan_child.side_chat = Some(SideChatOrigin {
            parent_session_id: Uuid::new_v4(),
            anchor: None,
        });
        orphan_child.status = SessionStatus::Working;

        let sessions = [
            parent,
            side,
            subagent,
            group,
            member,
            idle_with_detached.clone(),
            failed_with_detached.clone(),
            idle_parent_with_child_detached,
            child_detached.clone(),
            idle_unused,
            removed_busy,
            orphan_child,
        ];
        let detached = HashSet::from([
            idle_with_detached.id,
            failed_with_detached.id,
            child_detached.id,
        ]);

        let tasks = collect_running_work_tasks(
            &sessions,
            &projects,
            &HashSet::from([removed.id]),
            Some(Path::new("/work/loose")),
            |id| detached.contains(&id),
        );
        assert_eq!(
            tasks,
            vec![
                RunningTaskSummary {
                    title: "Failed proc".into(),
                    project: "raku".into(),
                },
                RunningTaskSummary {
                    title: "Watcher".into(),
                    project: tr!("project.no_project_name"),
                },
                RunningTaskSummary {
                    title: "Group task".into(),
                    project: "raku".into(),
                },
                RunningTaskSummary {
                    title: "Parent task".into(),
                    project: "raku".into(),
                },
                RunningTaskSummary {
                    title: "Child detached".into(),
                    project: "raku".into(),
                },
            ]
        );
    }

    #[test]
    fn quit_running_detail_formats_one_many_more_and_truncates_utf8_titles() {
        let long_title = "你".repeat(MAX_QUIT_TITLE_CHARS + 5);
        let truncated = truncate_quit_title(&long_title, MAX_QUIT_TITLE_CHARS);
        assert_eq!(truncated.chars().count(), MAX_QUIT_TITLE_CHARS + 1);
        assert!(truncated.ends_with('…'));

        let one = vec![RunningTaskSummary {
            title: truncated.clone(),
            project: tr!("project.no_project_name"),
        }];
        let one_detail = quit_running_detail(&one);
        assert!(one_detail.starts_with(&tr!("quit.running_detail_one")));
        assert!(one_detail.contains(&format!(
            "• {truncated} ({})",
            tr!("project.no_project_name")
        )));
        assert!(!one_detail.contains(&tr!("quit.running_more", count = 1)));

        let five: Vec<_> = (1..=5)
            .map(|i| RunningTaskSummary {
                title: format!("Task {i}"),
                project: "raku".into(),
            })
            .collect();
        let five_detail = quit_running_detail(&five);
        assert!(five_detail.starts_with(&tr!("quit.running_detail_other", count = 5)));
        assert!(five_detail.contains("• Task 1 (raku)\n• Task 2 (raku)\n• Task 3 (raku)"));
        assert!(!five_detail.contains("Task 4"));
        assert!(five_detail.ends_with(&tr!("quit.running_more", count = 2)));
    }
}
