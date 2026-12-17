//! Who answers a permission request. A subagent or group member is a hidden
//! child session with no view of its own, so its requests are answered from
//! the task or group it works for, oldest first, alongside that session's
//! own. The request itself stays on the child's runtime, whose driver is the
//! one waiting for the answer.

use super::*;

impl Raku {
    /// The session whose view answers `session`'s permission requests: a
    /// subagent's task, a group member's group, otherwise the session itself.
    fn approval_owner(session: &AgentSession) -> Uuid {
        session
            .subagent
            .as_ref()
            .map(|origin| origin.parent_session_id)
            .or_else(|| {
                session
                    .group_member
                    .as_ref()
                    .map(|origin| origin.group_session_id)
            })
            .unwrap_or(session.id)
    }

    /// Sessions blocked on a permission request that `owner`'s view answers,
    /// oldest request first. Walks only live runtimes, and looks a session up
    /// only for a runtime that is waiting, so a frame can afford it.
    pub(super) fn pending_approvals(&self, owner: Uuid) -> Vec<Uuid> {
        let mut pending = self
            .runtimes
            .iter()
            .filter_map(|(id, runtime)| {
                runtime
                    .pending_approvals
                    .front()
                    .map(|approval| (approval.requested_at, *id))
            })
            .filter(|(_, id)| self.approval_owner_of(*id) == Some(owner))
            .collect::<Vec<_>>();
        pending.sort_by_key(|(at, _)| *at);
        pending.into_iter().map(|(_, id)| id).collect()
    }

    /// Whether a subagent or member of `owner` is waiting for the user to
    /// approve something. Cheap enough for a sidebar row.
    pub(super) fn awaits_child_approval(&self, owner: Uuid) -> bool {
        self.runtimes.iter().any(|(id, runtime)| {
            *id != owner
                && !runtime.pending_approvals.is_empty()
                && self.approval_owner_of(*id) == Some(owner)
        })
    }

    /// Whether `session` itself is blocked on a permission request.
    pub(super) fn awaits_approval(&self, session: Uuid) -> bool {
        self.runtimes
            .get(&session)
            .is_some_and(|runtime| !runtime.pending_approvals.is_empty())
    }

    pub(super) fn approval_owner_of(&self, session_id: Uuid) -> Option<Uuid> {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(Self::approval_owner)
    }

    /// The name a request from `session_id` is labelled with in its owner's
    /// view; `None` for the owner's own requests.
    pub(super) fn approval_requester_name(&self, session_id: Uuid) -> Option<String> {
        let session = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)?;
        session
            .group_member
            .as_ref()
            .map(|origin| origin.name.clone())
            .or_else(|| session.subagent.as_ref().map(|origin| origin.agent.clone()))
    }
}
