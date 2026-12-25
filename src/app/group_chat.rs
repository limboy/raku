//! Group chats: a listed task where the user talks with several agents.
//!
//! A group runs no provider of its own. Its members are hidden child
//! sessions, launched and observed the way subagents are. A user message
//! starts a round: the addressed members answer in turn (or in parallel),
//! each brought up to date with one message holding what was said since its
//! last turn, and each settled reply is appended to the group with its
//! speaker. See [docs/group-chat.md](../../docs/group-chat.md).

use std::collections::VecDeque;

use super::*;
use crate::model::{
    GroupDefaultReply, GroupMember, GroupMemberOrigin, GroupMembershipEvent, GroupReplyOrder,
    GroupRoute, GroupSpec, MessageError, MessageReply, MessageSpeaker, SubagentDefinition,
};
use raku_protocol::group::{
    MAX_GROUP_MEMBERS, MAX_LIVE_GROUP_MEMBERS, format_group_delta,
    format_group_instructions_update, group_delta, group_member_preamble, messages_through,
};

pub(super) mod dialog;

use crate::ui::ActivationExt as _;

const READ_ONLY_ICON: &str = "icons/ant/eye.svg";

/// A round in progress. Rounds live only in memory: replies that settled are
/// already group messages, and a member cut off by a quit is interrupted like
/// any orphaned runtime, so nothing needs repairing on relaunch.
struct ActiveRound {
    /// The group turn the round answers.
    turn_id: Uuid,
    /// Members still to start, in reply order.
    waiting: VecDeque<Uuid>,
    /// Members started and not yet settled.
    live: Vec<Uuid>,
    /// Each started member's turn count before its turn began, so a turn
    /// that never started is not mistaken for its previous one.
    started_after: HashMap<Uuid, usize>,
    order: GroupReplyOrder,
    /// Newest group message a member of a parallel round reads. Members past
    /// the concurrency limit, and writers taking turns, start after others
    /// have answered, and must not see those replies until the next round.
    /// `None` in turn, where each member builds on the replies before it.
    boundary: Option<Uuid>,
    /// The round's user attachments, handed to every member it addresses.
    attachments: Vec<MessageAttachment>,
    /// Stop was pressed: start nobody else, and cancel live members as soon
    /// as their runtime can be stopped.
    stopped: bool,
    /// The round addresses a member that may edit, so it is checkpointed
    /// like a task's turn: a baseline before anyone edits, and an ending
    /// snapshot when it settles, which the transcript shows as changed files.
    checkpointed: bool,
    /// The baseline is still being captured. Members that may edit wait for
    /// it, an in-turn round waits entirely, and the round cannot settle.
    baseline_pending: bool,
    /// Only one writable member may run at a time in a shared project
    /// checkout. "No project" groups run writable members in parallel.
    serialize_writers: bool,
    /// The round asks one member again after its reply failed. The group's
    /// settled turn was reopened for it rather than begun anew.
    retry: Option<MemberRetry>,
}

/// What a retry round sends its one member.
struct MemberRetry {
    /// The prompt the member's failed turn was sent, sent again unchanged.
    /// `None` when it never received one; it is then brought up to date as
    /// in any round.
    resend: Option<ComposerSubmission>,
    /// Whether the retried member produced a reply (`Some(true)`), failed
    /// (`Some(false)`), or left before settling (`None`).
    outcome: Option<bool>,
}

impl ActiveRound {
    /// The position in `waiting` of the next member to start, or `None` when
    /// nobody may start yet. `writable` says whether a member would edit.
    fn next_to_start(&self, writable: impl Fn(Uuid) -> bool) -> Option<usize> {
        let limit = match self.order {
            GroupReplyOrder::InTurn => 1,
            GroupReplyOrder::Parallel => MAX_LIVE_GROUP_MEMBERS,
        };
        // Until the baseline lands an in-turn round keeps its order by
        // starting no one.
        if self.stopped
            || self.live.len() >= limit
            || (self.baseline_pending && self.order == GroupReplyOrder::InTurn)
        {
            return None;
        }
        // Members that edit take turns when `serialize_writers` is set (shared
        // project checkouts), so two never change the same files at once;
        // "No project" groups allow parallel writers. `baseline_pending` still
        // gates any writer before the baseline exists, and readers may pass a
        // writer that is held back.
        let writer_held = self.baseline_pending
            || (self.serialize_writers && self.live.iter().any(|member| writable(*member)));
        self.waiting
            .iter()
            .position(|member| !writer_held || !writable(*member))
    }

    /// Everyone has answered. A round stopped before its baseline landed
    /// settles only once it has, so the ending snapshot never races it.
    fn is_done(&self) -> bool {
        self.live.is_empty() && self.waiting.is_empty() && !self.baseline_pending
    }
}

/// What the New Group Chat dialog asks for.
pub(super) struct NewGroup {
    pub(super) project_id: Uuid,
    pub(super) name: String,
    /// Members in roster order, each with its provider resolved.
    pub(super) agents: Vec<SubagentDefinition>,
    pub(super) reply_order: GroupReplyOrder,
    /// The index in `agents` of the member that answers a message that
    /// mentions no one; `None` means everyone answers.
    pub(super) default_member: Option<usize>,
}

/// One member the Edit Group form keeps or adds, in roster order.
pub(super) enum EditedMember {
    /// Already in the group, or removed earlier and brought back with its own
    /// session, so it keeps its context and catch-up point.
    Existing(Uuid),
    /// A new member from an agent, with its provider resolved.
    New(SubagentDefinition),
}

/// What the Edit Group form saves.
pub(super) struct GroupEdit {
    pub(super) group_id: Uuid,
    pub(super) name: String,
    pub(super) members: Vec<EditedMember>,
    pub(super) reply_order: GroupReplyOrder,
    /// The index in `members` of the member that answers a message that
    /// mentions no one; `None` means everyone answers.
    pub(super) default_member: Option<usize>,
}

/// A new member's hidden session, under the group's access.
fn new_member_session(
    project_id: Uuid,
    group_id: Uuid,
    group_mode: RuntimeMode,
    group_read_only: bool,
    agent: SubagentDefinition,
) -> Option<(GroupMember, AgentSession)> {
    let provider = agent.provider?;
    let mut member = AgentSession::new(project_id, provider);
    member.model = agent.model.clone();
    member.reasoning_effort = agent.reasoning_effort.clone();
    // A read & write agent runs under the group's access, as a subagent runs
    // under its task's; one whose provider can't (or when the group is
    // read-only) is read-only instead, never wider.
    let (runtime_mode, read_only) =
        subagents::subagent_access(group_read_only || agent.read_only, provider, group_mode);
    member.runtime_mode = runtime_mode;
    member.set_title(&agent.name);
    member.group_member = Some(GroupMemberOrigin {
        group_session_id: group_id,
        name: agent.name.clone(),
        read_only,
        seen_through: None,
        needs_preamble: false,
    });
    Some((
        GroupMember {
            session_id: member.id,
            writer: !agent.read_only,
            agent,
            removed: false,
            instructions_updated: false,
        },
        member,
    ))
}

/// Apply an updated agent definition from Settings to an active group member.
/// Returns whether the member's stored definition or writer flag changed.
/// An unsupported provider (one that cannot launch a child session) is ignored
/// so editing Settings never breaks an existing group member.
fn sync_member_from_agent(
    member: &mut GroupMember,
    agent: &SubagentDefinition,
    allow_rename: bool,
) -> bool {
    let mut updated = member.agent.clone();
    if allow_rename {
        updated.name = agent.name.clone();
    }
    updated.description = agent.description.clone();
    updated.instructions = agent.instructions.clone();
    updated.read_only = agent.read_only;
    updated.enabled = agent.enabled;
    updated.builtin = agent.builtin;
    match agent.provider {
        Some(provider) if dialog::member_capable(provider) => {
            updated.provider = Some(provider);
            updated.model = agent.model.clone();
            updated.reasoning_effort = agent.reasoning_effort.clone();
        }
        None => {
            // An agent with no pinned provider keeps the member's resolved
            // provider, and adopts model/effort if any were configured.
            updated.model = agent.model.clone();
            updated.reasoning_effort = agent.reasoning_effort.clone();
        }
        Some(_) => {
            // Provider cannot run as a group member; keep the existing
            // provider/model/effort so this member stays runnable.
        }
    }
    let writer = !updated.read_only;
    let instructions_changed = member.agent.instructions.trim() != updated.instructions.trim();
    if member.agent == updated && member.writer == writer {
        return false;
    }
    member.agent = updated;
    member.writer = writer;
    if instructions_changed {
        member.instructions_updated = true;
    }
    true
}

/// The transcript line for a member joining or leaving. Its speaker tells
/// the other members in their next delta.
fn membership_notice(member: &GroupMember, event: GroupMembershipEvent) -> Message {
    let text = match event {
        GroupMembershipEvent::Joined { .. } => tr!("group.member_joined", name = member.name()),
        GroupMembershipEvent::Left => tr!("group.member_left", name = member.name()),
    };
    let mut message = Message::new(MessageRole::System, text);
    message.speaker = Some(MessageSpeaker {
        event: Some(event),
        ..MessageSpeaker::member(member.session_id, member.name())
    });
    message
}

fn order_label(order: GroupReplyOrder) -> String {
    match order {
        GroupReplyOrder::InTurn => tr!("group.order_in_turn"),
        GroupReplyOrder::Parallel => tr!("group.order_parallel"),
    }
}

/// "Everyone · All at once", "2 members · In turn", or "reviewer answers":
/// the order only matters once several members answer.
fn route_summary(
    members: &[(Uuid, String)],
    recipients: &[Uuid],
    order: GroupReplyOrder,
) -> String {
    if let [only] = recipients
        && let Some((_, name)) = members.iter().find(|(id, _)| id == only)
    {
        return tr!("group.default_member", name = name);
    }
    let who = if recipients.len() == members.len() {
        tr!("group.route_everyone")
    } else {
        tr!("group.route_count", count = recipients.len())
    };
    format!("{who} · {}", order_label(order))
}

/// Who a queued message goes to, when a choice or a reply decides it rather
/// than the group's settings. A message that only mentions members shows them
/// in its own text.
pub(super) fn queued_group_recipient(
    session: &AgentSession,
    message: &QueuedMessage,
) -> Option<String> {
    let spec = session.group_chat.as_ref()?;
    let answer = message.route.and_then(|route| route.answer);
    if answer == Some(GroupDefaultReply::All) {
        return Some(tr!("group.route_everyone"));
    }
    if answer.is_none() && message.reply_to.is_none() {
        return None;
    }
    let names: Vec<&str> = spec
        .routed_members(
            message.visible_content(),
            &message.tokens,
            message.reply_to.as_ref(),
            message.route.as_ref(),
        )
        .into_iter()
        .filter_map(|id| spec.member(id).map(GroupMember::name))
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// The newest message that is no longer streaming: how far a member handed
/// `messages` has been brought up to date.
fn newest_settled_message(messages: &[Message]) -> Option<Uuid> {
    messages
        .iter()
        .rev()
        .find(|message| !message.streaming)
        .map(|message| message.id)
}

/// How far a member handed `messages` has been brought up to date: the newest
/// settled message that belongs to a round. Rewinding removes whole rounds, so
/// a member that saw a removed one is left pointing at a missing message. A
/// notice belongs to no round and would hide that, so it may repeat instead.
fn caught_up_through(messages: &[Message]) -> Option<Uuid> {
    messages
        .iter()
        .rev()
        .find(|message| !message.streaming && message.turn_id.is_some())
        .map(|message| message.id)
}

/// Whether a member's thread holds part of the conversation that `messages`,
/// the group's, no longer does.
fn saw_removed_message(messages: &[Message], origin: &GroupMemberOrigin) -> bool {
    origin
        .seen_through
        .is_some_and(|id| !messages.iter().any(|message| message.id == id))
}

/// The roster after an edit: kept and added members in the order chosen, then
/// everyone else marked removed, so their replies keep their speaker.
fn edited_roster(mut members: Vec<GroupMember>, keep: &[Uuid]) -> Vec<GroupMember> {
    let mut roster = Vec::with_capacity(members.len());
    for id in keep {
        if let Some(index) = members.iter().position(|member| member.session_id == *id) {
            let mut member = members.remove(index);
            member.removed = false;
            roster.push(member);
        }
    }
    for mut member in members {
        member.removed = true;
        roster.push(member);
    }
    roster
}

/// What a member's row shows while a round runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MemberRoundStatus {
    Waiting,
    Replying,
    /// Replying, and blocked until the user answers a permission request.
    NeedsApproval,
}

#[derive(Default)]
pub(super) struct GroupChatState {
    rounds: HashMap<Uuid, ActiveRound>,
    /// Member → group, rebuilt only when groups or members change.
    index: RefCell<Option<Rc<HashMap<Uuid, Uuid>>>>,
    /// Settling a member can stop sessions, which reconciles again.
    reconciling: bool,
    pub(super) dialog: Option<dialog::GroupDialogState>,
    /// Whether the main composer currently shows the group placeholder.
    group_placeholder: Cell<bool>,
    /// Waiting members whose saved transcript failed to load; the round
    /// reports them instead of waiting on them.
    unloadable: HashSet<Uuid>,
    /// Per group, the member reply the composer's next message answers.
    reply_targets: HashMap<Uuid, MessageReply>,
    /// Per group, who the composer's next message goes to when that is not
    /// left to the group's settings.
    routes: HashMap<Uuid, GroupRoute>,
}

impl GroupChatState {
    /// Whether a drain has rounds to advance.
    pub(super) fn has_work(&self) -> bool {
        !self.rounds.is_empty()
    }

    /// Group sessions currently running an in-memory round.
    pub(super) fn active_round_ids(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.rounds.keys().copied()
    }
}

/// Notification body for a settled group round, or `None` when no turn-end
/// banner should be shown.
///
/// For a member retry, the retried member's own outcome decides the banner
/// instead of the turn's aggregate `status`, which still includes replies
/// from before the retry.
fn group_round_notification_body(status: TurnStatus, round: &ActiveRound) -> Option<String> {
    if round.stopped {
        return None;
    }
    let effective = match round.retry.as_ref() {
        Some(retry) => match retry.outcome {
            Some(true) => TurnStatus::Completed,
            Some(false) => TurnStatus::Failed,
            None => TurnStatus::Interrupted,
        },
        None => status,
    };
    match effective {
        TurnStatus::Completed => Some(tr!("session.turn_completed")),
        TurnStatus::Failed => Some(tr!("session.stopped")),
        TurnStatus::Interrupted | TurnStatus::Running => None,
    }
}

/// A member's final reply, or why there is none.
fn member_reply(session: &AgentSession) -> Result<String, (String, Option<String>)> {
    let Some(turn) = session.turns.last() else {
        return Err((tr!("group.member_not_started"), None));
    };
    let last_reply = session
        .messages
        .iter()
        .rev()
        .take_while(|message| message.role != MessageRole::User)
        .find(|message| {
            message.role == MessageRole::Assistant && !message.visible_content().trim().is_empty()
        });
    match turn.status {
        TurnStatus::Completed => last_reply
            .filter(|message| message.error.is_none())
            .map(|message| message.visible_content().trim().to_owned())
            .ok_or_else(|| (tr!("group.member_no_reply"), None)),
        TurnStatus::Interrupted | TurnStatus::Running => Err((tr!("group.member_stopped"), None)),
        TurnStatus::Failed => Err((
            tr!("group.member_failed"),
            last_reply.and_then(|message| {
                message
                    .error
                    .as_ref()
                    .and_then(|error| error.detail.clone())
                    .or_else(|| Some(message.visible_content().trim().to_owned()))
            }),
        )),
    }
}

impl Raku {
    fn group_index(&self) -> Rc<HashMap<Uuid, Uuid>> {
        if let Some(index) = self.group_chat.index.borrow().as_ref() {
            return index.clone();
        }
        let index: Rc<HashMap<Uuid, Uuid>> = Rc::new(
            self.state
                .sessions
                .iter()
                .filter_map(|session| {
                    let origin = session.group_member.as_ref()?;
                    Some((session.id, origin.group_session_id))
                })
                .collect(),
        );
        *self.group_chat.index.borrow_mut() = Some(index.clone());
        index
    }

    pub(super) fn invalidate_group_index(&self) {
        self.group_chat.index.borrow_mut().take();
    }

    /// The group `member` belongs to.
    pub(super) fn group_of_member(&self, member: Uuid) -> Option<Uuid> {
        self.group_index().get(&member).copied()
    }

    pub(super) fn group_member_ids_for(&self, group: Uuid) -> Vec<Uuid> {
        self.group_index()
            .iter()
            .filter(|(_, owner)| **owner == group)
            .map(|(member, _)| *member)
            .collect()
    }

    pub(super) fn is_group_session(&self, session_id: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .any(|session| session.id == session_id && session.is_group())
    }

    /// Whether events on `session_id` change what the selected view shows:
    /// a member's stream is drawn in its group's transcript.
    pub(super) fn selected_group_has_member(&self, session_id: Uuid) -> bool {
        self.state
            .selected_session
            .is_some_and(|selected| self.group_of_member(session_id) == Some(selected))
    }

    /// Name and detail for a live member row of the selected group.
    pub(super) fn group_member_identity(&self, member: Uuid, name: &str) -> SpeakerIdentity {
        SpeakerIdentity {
            name: SharedString::from(name.to_owned()),
            detail: self.group_member_detail(member),
        }
    }

    /// Whether a reply by `member` in the selected group can be answered:
    /// the member is still in the group.
    pub(super) fn group_member_can_be_answered(&self, member: Uuid) -> bool {
        self.selected_session()
            .and_then(|group| group.group_chat.as_ref()?.member(member))
            .is_some_and(|member| !member.removed)
    }

    /// Name and detail for a settled reply of the selected group.
    pub(super) fn group_speaker_identity(&self, speaker: &MessageSpeaker) -> SpeakerIdentity {
        SpeakerIdentity {
            name: SharedString::from(speaker.name.clone()),
            detail: self.group_speaker_detail(speaker),
        }
    }

    /// "Provider · Model · Effort" for a live member row of the selected group,
    /// read from the group's own roster so a row never scans other sessions.
    fn group_member_detail(&self, member: Uuid) -> Option<SharedString> {
        let spec = self.selected_session()?.group_chat.as_ref()?;
        let member = spec.member(member)?;
        let provider = member.agent.provider?;
        Some(self.format_group_speaker_detail(
            provider,
            member.agent.model.as_deref(),
            member.agent.reasoning_effort.as_deref(),
            member.removed,
        ))
    }

    /// "Provider · Model · Effort" for a settled reply: uses the provider,
    /// model, and effort snapshotted on `speaker` when the reply settled so
    /// later Settings edits don't rewrite past headers, falling back to the
    /// roster for older rows.
    fn group_speaker_detail(&self, speaker: &MessageSpeaker) -> Option<SharedString> {
        let spec = self.selected_session()?.group_chat.as_ref()?;
        let member = spec.member(speaker.member_session_id);
        let (provider, model, reasoning_effort) = match speaker.provider {
            Some(provider) => {
                let fallback_effort = member
                    .filter(|member| {
                        member.agent.provider == Some(provider)
                            && member.agent.model.as_deref() == speaker.model.as_deref()
                    })
                    .and_then(|member| member.agent.reasoning_effort.as_deref());
                (
                    provider,
                    speaker.model.as_deref(),
                    speaker.reasoning_effort.as_deref().or(fallback_effort),
                )
            }
            None => {
                let agent = &member?.agent;
                (
                    agent.provider?,
                    agent.model.as_deref(),
                    agent.reasoning_effort.as_deref(),
                )
            }
        };
        let removed = member.is_some_and(|member| member.removed);
        Some(self.format_group_speaker_detail(provider, model, reasoning_effort, removed))
    }

    fn format_group_speaker_detail(
        &self,
        provider: ProviderKind,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
        removed: bool,
    ) -> SharedString {
        let probe = self.provider_probe(provider);
        let model = model.or_else(|| {
            probe
                .and_then(ProviderProbe::preferred_model)
                .map(|model| model.id.as_str())
        });
        let model_meta = model.and_then(|id| probe.and_then(|probe| probe.model(id)));
        let effort_id = reasoning_effort
            .filter(|effort| {
                model_meta.is_none_or(|meta| {
                    meta.reasoning_efforts.is_empty()
                        || meta.reasoning_efforts.iter().any(|opt| opt.id == *effort)
                })
            })
            .or_else(|| model_meta.and_then(|meta| meta.default_reasoning_effort.as_deref()));
        let effort_label = effort_id.map(|effort| {
            model_meta
                .and_then(|meta| meta.reasoning_efforts.iter().find(|opt| opt.id == effort))
                .map(|opt| opt.label.as_str())
                .unwrap_or(effort)
        });
        let mut detail = format!(
            "{} · {}",
            provider.short_name(),
            self.model_display_name(provider, model)
        );
        if let Some(effort) = effort_label {
            detail.push_str(" · ");
            detail.push_str(effort);
        }
        // Its replies stay; the tag says why it no longer answers.
        if removed {
            detail.push_str(" · ");
            detail.push_str(&tr!("group.member_left_tag"));
        }
        detail.into()
    }

    /// A member's place in its group's current round, if it has one.
    pub(super) fn member_round_status(
        &self,
        group: Uuid,
        member: Uuid,
    ) -> Option<MemberRoundStatus> {
        let round = self.group_chat.rounds.get(&group)?;
        if round.live.contains(&member) && self.awaits_approval(member) {
            Some(MemberRoundStatus::NeedsApproval)
        } else if round.live.contains(&member) {
            Some(MemberRoundStatus::Replying)
        } else if round.waiting.contains(&member) {
            Some(MemberRoundStatus::Waiting)
        } else {
            None
        }
    }

    /// The current round's members in the order they answer: live ones
    /// first, then those still waiting.
    pub(super) fn group_round_members(&self, group: Uuid) -> Vec<(Uuid, MemberRoundStatus)> {
        let Some(round) = self.group_chat.rounds.get(&group) else {
            return Vec::new();
        };
        round
            .live
            .iter()
            .map(|member| (*member, MemberRoundStatus::Replying))
            .chain(
                round
                    .waiting
                    .iter()
                    .map(|member| (*member, MemberRoundStatus::Waiting)),
            )
            .collect()
    }

    /// Creates a group and its members, selects it, and focuses the composer.
    pub(super) fn create_group_chat(
        &mut self,
        new: NewGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Uuid> {
        let NewGroup {
            project_id,
            name,
            agents,
            reply_order,
            default_member,
        } = new;
        let first_provider = agents.first().and_then(|agent| agent.provider)?;
        let mut group = AgentSession::new(project_id, first_provider);
        let group_id = group.id;
        // The group's access is what its read & write members run under. It
        // starts from the access the user last chose for a task.
        group.runtime_mode = self.state.last_runtime_mode;
        let mut members = Vec::new();
        let mut member_sessions = Vec::new();
        for agent in agents {
            let (member, session) =
                new_member_session(project_id, group_id, group.runtime_mode, false, agent)?;
            members.push(member);
            member_sessions.push(session);
        }
        if members.is_empty() {
            return None;
        }
        group.model = members[0].agent.model.clone();
        let title = name.trim();
        if !title.is_empty() {
            group.set_title(title);
        } else {
            let names: Vec<&str> = members.iter().map(GroupMember::name).collect();
            group.set_title(names.join(", "));
        }
        let default_reply = match default_member.and_then(|index| members.get(index)) {
            Some(member) => GroupDefaultReply::Member(member.session_id),
            None => GroupDefaultReply::All,
        };
        group.group_chat = Some(GroupSpec {
            members,
            reply_order,
            default_reply,
            read_only: false,
        });
        for member in member_sessions {
            self.state.push_session(member);
        }
        self.state.push_session(group);
        self.invalidate_group_index();
        self.select_session(group_id, cx);
        window.focus(&self.composer_focus(cx), cx);
        self.save();
        cx.notify();
        Some(group_id)
    }

    /// Answer a group message the composer or queue submitted: its turn has
    /// begun, so start the members it addresses.
    pub(super) fn start_group_round(
        &mut self,
        group_id: Uuid,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
        else {
            return;
        };
        let (Some(spec), Some(turn_id)) = (group.group_chat.clone(), group.active_turn_id()) else {
            return;
        };
        let text = submission.human_prompt();
        let addressed = spec.routed_members(
            &text,
            &submission.tokens,
            submission.reply_to.as_ref(),
            submission.route.as_ref(),
        );
        let order = submission
            .route
            .and_then(|route| route.order)
            .unwrap_or(spec.reply_order);
        if addressed.is_empty() {
            if let Some(session) = self.state.session_mut(group_id) {
                session.push_error_message(tr!("group.no_members"), None);
                session.status = SessionStatus::Idle;
            }
            self.finish_active_turn(group_id, TurnStatus::Failed);
            self.save();
            cx.notify();
            return;
        }
        // Only a member that may edit can change the workspace. Its agent's
        // access decides, not the group's current mode, so a group switched
        // out of Read-only mid-round still has a baseline to diff against.
        // "No project" groups have no Git checkpoints and allow parallel writers.
        let projectless = self.project_is_projectless(group.project_id);
        let checkpointed = !projectless
            && addressed
                .iter()
                .any(|member| spec.member(*member).is_some_and(|member| member.writer));
        let baseline = checkpointed
            .then(|| {
                let turn_count = group.turns.last()?.turn_count;
                let path = self.workspace_path_for_session(group)?.to_path_buf();
                Some((turn_count, path))
            })
            .flatten();
        let boundary = (order == GroupReplyOrder::Parallel)
            .then(|| newest_settled_message(&group.messages))
            .flatten();
        if let Some(session) = self.state.session_mut(group_id) {
            session.status = SessionStatus::Working;
            if let Some(turn) = session.turns.last_mut() {
                turn.provider_turn_started = true;
            }
        }
        self.group_chat.rounds.insert(
            group_id,
            ActiveRound {
                turn_id,
                waiting: addressed.into(),
                live: Vec::new(),
                started_after: HashMap::new(),
                order,
                boundary,
                attachments: submission.attachments,
                stopped: false,
                checkpointed,
                baseline_pending: baseline.is_some(),
                serialize_writers: !projectless,
                retry: None,
            },
        );
        if let Some((turn_count, path)) = baseline {
            self.capture_group_round_baseline(group_id, turn_id, turn_count, path, cx);
        }
        self.advance_group_round(group_id, cx);
        self.save();
        cx.notify();
    }

    /// Snapshot the workspace before a round's members may edit it, as a
    /// task's turn does in preparation. Members run no preparation of their
    /// own (they are children), so the group's turn owns the baseline.
    fn capture_group_round_baseline(
        &mut self,
        group_id: Uuid,
        turn_id: Uuid,
        turn_count: usize,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let captured = cx
                .background_executor()
                .spawn(async move {
                    match workspace.request(raku_client::WorkspaceOperation::CaptureTurnStart {
                        cwd,
                        session_id: group_id,
                        turn_count,
                    })? {
                        raku_client::WorkspaceResult::Ack => Ok(()),
                        _ => anyhow::bail!("the daemon returned an invalid workspace response"),
                    }
                })
                .await;
            let _ = raku.update(cx, |raku, cx| {
                raku.finish_group_round_baseline(group_id, turn_id, captured, cx);
            });
        })
        .detach();
    }

    /// The baseline landed: let the held members start. A failed capture
    /// still lets the round run, as a task's turn does, with a warning.
    fn finish_group_round_baseline(
        &mut self,
        group_id: Uuid,
        turn_id: Uuid,
        captured: anyhow::Result<()>,
        cx: &mut Context<Self>,
    ) {
        let Some(round) = self
            .group_chat
            .rounds
            .get_mut(&group_id)
            .filter(|round| round.turn_id == turn_id)
        else {
            return;
        };
        round.baseline_pending = false;
        if let Err(error) = captured
            && self.state.selected_session == Some(group_id)
        {
            self.show_toast(tr!("errors.capture_pre_turn_checkpoint", error = error));
        }
        self.advance_group_round(group_id, cx);
        cx.notify();
    }

    /// Start waiting members up to the round's limit, and finish the round
    /// once everyone has answered. Returns whether it settled a member.
    fn advance_group_round(&mut self, group_id: Uuid, cx: &mut Context<Self>) -> bool {
        // After a restart a member is only its list row. Its turn must run on
        // the full transcript: the store saves only loaded sessions, and the
        // member's turns and catch-up point live in that transcript. Fetch
        // every waiting member at once so in-turn rounds don't load serially.
        let unloaded: Vec<Uuid> = self
            .group_chat
            .rounds
            .get(&group_id)
            .into_iter()
            .flat_map(|round| round.waiting.iter().copied())
            .filter(|member| self.member_needs_load(*member))
            .collect();
        for member in unloaded {
            self.ensure_session_loaded(member, cx);
        }
        let mut settled = false;
        loop {
            let Some(round) = self.group_chat.rounds.get(&group_id) else {
                return settled;
            };
            let Some(position) =
                round.next_to_start(|member| self.member_is_writable(group_id, member))
            else {
                break;
            };
            let member = round.waiting[position];
            let failed = self.group_chat.unloadable.remove(&member);
            if !failed && self.member_needs_load(member) {
                // Loading resumes the round when it lands.
                break;
            }
            let Some(round) = self.group_chat.rounds.get_mut(&group_id) else {
                return settled;
            };
            round.waiting.remove(position);
            round.live.push(member);
            let attachments = round.attachments.clone();
            let turns_before = self
                .state
                .sessions
                .iter()
                .find(|session| session.id == member)
                .map_or(0, |session| session.turns.len());
            if let Some(round) = self.group_chat.rounds.get_mut(&group_id) {
                round.started_after.insert(member, turns_before);
            }
            if failed {
                // Its transcript is out of reach, so it never starts.
                self.settle_member(group_id, member);
                settled = true;
                continue;
            }
            self.start_member_turn(group_id, member, attachments, cx);
        }
        if self
            .group_chat
            .rounds
            .get(&group_id)
            .is_some_and(ActiveRound::is_done)
        {
            self.finish_group_round(group_id, cx);
        }
        settled
    }

    /// Whether `member` exists but only as its startup list row.
    fn member_needs_load(&self, member: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == member)
            .is_some_and(|session| !session.detail_loaded)
    }

    /// A member's transcript failed to load: if a round is waiting on it,
    /// report it there rather than wait forever.
    pub(super) fn group_member_load_failed(&mut self, member: Uuid, cx: &mut Context<Self>) {
        let waiting = self
            .group_chat
            .rounds
            .values()
            .any(|round| round.waiting.contains(&member));
        if waiting {
            self.group_chat.unloadable.insert(member);
            self.reconcile_group_rounds(cx);
        }
    }

    /// Bring `member` up to date and start its turn.
    fn start_member_turn(
        &mut self,
        group_id: Uuid,
        member_id: Uuid,
        attachments: Vec<MessageAttachment>,
        cx: &mut Context<Self>,
    ) {
        // Any group-access or Settings change deferred while this member was
        // busy or unloaded lands now, before its next turn begins.
        self.sync_group_member_runtime_settings(group_id, member_id, cx);
        // One that was not loaded when the group was rewound still knows what
        // was removed.
        if self.member_saw_removed_message(group_id, member_id) {
            self.reset_member_thread(member_id);
        }
        if let Some(resend) = self
            .group_chat
            .rounds
            .get(&group_id)
            .and_then(|round| round.retry.as_ref()?.resend.clone())
        {
            // A retry repeats the failed turn's prompt; what the group said
            // since reaches the member on its next round, as usual.
            self.submit_submission_for_session(member_id, resend, cx);
            return;
        }
        let Some(group) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
        else {
            return;
        };
        let Some(spec) = group.group_chat.as_ref() else {
            return;
        };
        let Some(member) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == member_id)
        else {
            return;
        };
        let Some(origin) = member.group_member.as_ref() else {
            return;
        };
        let boundary = self
            .group_chat
            .rounds
            .get(&group_id)
            .and_then(|round| round.boundary);
        let messages = messages_through(&group.messages, boundary);
        let delta = group_delta(messages, member_id, origin.seen_through);
        let mut prompt = String::new();
        let send_preamble = member.turns.is_empty() || origin.needs_preamble;
        if let Some(definition) = spec.member(member_id) {
            if send_preamble {
                prompt.push_str(&group_member_preamble(spec, definition));
            } else if definition.instructions_updated {
                prompt.push_str(&format_group_instructions_update(definition));
            }
        }
        prompt.push_str(&format_group_delta(&delta));
        let newest = caught_up_through(messages);
        let display = group
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::User)
            .map(|message| message.visible_content().to_owned())
            .unwrap_or_default();
        if let Some(member) = self.state.session_mut(member_id)
            && let Some(origin) = member.group_member.as_mut()
        {
            origin.seen_through = newest;
            origin.needs_preamble = false;
        }
        if let Some(group) = self.state.session_mut(group_id)
            && let Some(spec) = group.group_chat.as_mut()
            && let Some(definition) = spec
                .members
                .iter_mut()
                .find(|member| member.session_id == member_id)
        {
            definition.instructions_updated = false;
        }
        self.submit_submission_for_session(
            member_id,
            ComposerSubmission {
                prompt,
                display_content: Some(display),
                attachments,
                tokens: Vec::new(),
                reply_to: None,
                route: None,
            },
            cx,
        );
    }

    /// Settle members whose turn ended, append their replies, and move each
    /// round on. Runs after every drain while a round is open.
    pub(super) fn reconcile_group_rounds(&mut self, cx: &mut Context<Self>) {
        if self.group_chat.reconciling || self.group_chat.rounds.is_empty() {
            return;
        }
        self.group_chat.reconciling = true;
        let groups: Vec<Uuid> = self.group_chat.rounds.keys().copied().collect();
        let mut settled_any = false;
        for group_id in groups.iter().copied() {
            let Some(round) = self.group_chat.rounds.get(&group_id) else {
                continue;
            };
            let stopped = round.stopped;
            let live = round.live.clone();
            for member_id in live {
                let preparing = self.submission_preparations.contains(&member_id);
                let busy = preparing
                    || self
                        .state
                        .sessions
                        .iter()
                        .find(|session| session.id == member_id)
                        .is_some_and(AgentSession::is_busy);
                if busy {
                    // A stopped round (or a member removed mid-round) cancels
                    // as soon as its runtime exists; preparation has no safe
                    // interrupt.
                    if (stopped || self.member_is_removed(group_id, member_id)) && !preparing {
                        self.cancel_session_turn(member_id, cx);
                    }
                    if self.member_is_busy(member_id) {
                        continue;
                    }
                }
                self.settle_member(group_id, member_id);
                settled_any = true;
            }
            settled_any |= self.advance_group_round(group_id, cx);
        }
        self.group_chat.reconciling = false;
        if settled_any {
            if self
                .state
                .selected_session
                .is_some_and(|selected| groups.contains(&selected))
            {
                self.sync_transcript_rows();
                self.remeasure_transcript_tail();
            }
            self.save();
            cx.notify();
        }
    }

    fn member_is_busy(&self, member_id: Uuid) -> bool {
        self.submission_preparations.contains(&member_id)
            || self
                .state
                .sessions
                .iter()
                .find(|session| session.id == member_id)
                .is_some_and(AgentSession::is_busy)
    }

    /// Whether any member is still working, even with no round open.
    pub(super) fn group_is_busy(&self, group_id: Uuid) -> bool {
        self.group_chat.rounds.contains_key(&group_id)
            || self
                .group_member_ids_for(group_id)
                .into_iter()
                .any(|member| self.member_is_busy(member))
    }

    fn member_saw_removed_message(&self, group_id: Uuid, member_id: Uuid) -> bool {
        let session = |id: Uuid| self.state.sessions.iter().find(|session| session.id == id);
        let (Some(group), Some(origin)) = (
            session(group_id),
            session(member_id).and_then(|member| member.group_member.as_ref()),
        ) else {
            return false;
        };
        saw_removed_message(&group.messages, origin)
    }

    /// Start `member_id` on a fresh provider thread with its next turn, which
    /// introduces the group again and catches it up from the transcript.
    fn reset_member_thread(&mut self, member_id: Uuid) {
        self.reset_session_runtime(member_id);
        if let Some(member) = self.state.session_mut(member_id) {
            member.provider_cursor = None;
            if let Some(origin) = member.group_member.as_mut() {
                origin.seen_through = None;
                origin.needs_preamble = true;
            }
        }
    }

    /// The group was rewound: members that saw a removed round forget it, and
    /// anything they left running stops now. Only a loaded member's changes
    /// are saved, so one that is not loaded resets before its next turn.
    pub(super) fn reset_rewound_members(&mut self, group_id: Uuid) {
        for member in self.group_member_ids_for(group_id) {
            if !self.member_needs_load(member)
                && !self.member_is_busy(member)
                && self.member_saw_removed_message(group_id, member)
            {
                self.reset_member_thread(member);
            }
        }
        // A reply staged in the composer may have gone with its round.
        let answers_removed = self
            .group_chat
            .reply_targets
            .get(&group_id)
            .is_some_and(|reply| {
                self.state
                    .sessions
                    .iter()
                    .find(|session| session.id == group_id)
                    .is_some_and(|group| {
                        !group
                            .messages
                            .iter()
                            .any(|message| message.id == reply.message_id)
                    })
            });
        if answers_removed {
            self.group_chat.reply_targets.remove(&group_id);
        }
    }

    fn member_is_removed(&self, group_id: Uuid, member_id: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
            .and_then(|group| group.group_chat.as_ref()?.member(member_id))
            .is_some_and(|member| member.removed)
    }

    /// Append `member`'s reply (or why there is none) to the group, and take
    /// it out of the round.
    fn settle_member(&mut self, group_id: Uuid, member_id: Uuid) {
        let Some(round) = self.group_chat.rounds.get_mut(&group_id) else {
            return;
        };
        round.live.retain(|id| *id != member_id);
        let turn_id = round.turn_id;
        let turns_before = round.started_after.get(&member_id).copied().unwrap_or(0);
        // A member removed while replying leaves no reply: what it had said
        // so far is dropped, and its "left" notice already explains it.
        if self.member_is_removed(group_id, member_id) {
            return;
        }
        let member = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == member_id);
        let name = member
            .and_then(|session| session.group_member.as_ref())
            .map(|origin| origin.name.clone())
            .unwrap_or_default();
        let provider = member.map(|session| session.provider);
        let model = member.and_then(|session| {
            session.model.clone().or_else(|| {
                self.provider_probe(session.provider)
                    .and_then(ProviderProbe::preferred_model)
                    .map(|model| model.id.clone())
            })
        });
        let reasoning_effort = member.and_then(|session| {
            session
                .turns
                .last()
                .and_then(|turn| turn.reasoning_effort.clone())
                .or_else(|| session.reasoning_effort.clone())
                .or_else(|| {
                    let model_id = model.as_deref()?;
                    self.provider_probe(session.provider)?
                        .model(model_id)?
                        .default_reasoning_effort
                        .clone()
                })
        });
        let reply = match member {
            None => Err((tr!("group.member_removed"), None)),
            Some(session) if session.turns.len() <= turns_before => {
                Err((tr!("group.member_not_started"), None))
            }
            Some(session) => member_reply(session),
        };
        let succeeded = reply.is_ok();
        if let Some(retry) = self
            .group_chat
            .rounds
            .get_mut(&group_id)
            .and_then(|round| round.retry.as_mut())
        {
            retry.outcome = Some(succeeded);
        }
        let mut message = match reply {
            Ok(text) => Message::new_for_turn(MessageRole::Assistant, text, turn_id),
            Err((headline, detail)) => {
                let mut message = Message::new_for_turn(MessageRole::Assistant, headline, turn_id);
                message.error = Some(MessageError { detail });
                message
            }
        };
        message.speaker = Some(MessageSpeaker {
            provider,
            model,
            reasoning_effort,
            ..MessageSpeaker::member(member_id, name)
        });
        if let Some(group) = self.state.session_mut(group_id) {
            group.messages.push(message);
            group.updated_at = unix_time();
        }
    }

    fn finish_group_round(&mut self, group_id: Uuid, cx: &mut Context<Self>) {
        let Some(round) = self.group_chat.rounds.remove(&group_id) else {
            return;
        };
        let replies: Vec<bool> = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
            .map(|session| {
                session
                    .messages
                    .iter()
                    .filter(|message| {
                        message.turn_id == Some(round.turn_id)
                            && message.role == MessageRole::Assistant
                            && message.speaker.is_some()
                    })
                    .map(|message| message.error.is_none())
                    .collect()
            })
            .unwrap_or_default();
        // A round whose every addressed member was removed before answering
        // has neither a reply nor a failure: it was cut short, not failed.
        let status = if round.stopped {
            TurnStatus::Interrupted
        } else if replies.iter().any(|ok| *ok) {
            TurnStatus::Completed
        } else if !replies.is_empty() {
            TurnStatus::Failed
        } else {
            TurnStatus::Interrupted
        };
        let task_notification = group_round_notification_body(status, &round).and_then(|body| {
            self.turn_end_notification_title(group_id, cx)
                .map(|title| (title, body))
        });
        if let Some(group) = self.state.session_mut(group_id) {
            group.status = if status == TurnStatus::Failed {
                SessionStatus::Failed
            } else {
                SessionStatus::Idle
            };
            group.last_reply_at = Some(unix_time());
        }
        let previous_kinds = self.snapshot_selected_transcript_rows(group_id);
        if round.retry.is_some() {
            // A retried round settled once already; settle it again without
            // re-marking its task unread.
            if let Some(group) = self.state.session_mut(group_id) {
                group.finish_active_turn(status);
            }
        } else {
            self.finish_active_turn(group_id, status);
        }
        if let Some(previous_kinds) = previous_kinds.as_deref() {
            self.splice_active_transcript_rows_after_visibility_change(previous_kinds);
        }
        // The round's edits, whoever made them, become one checkpoint on the
        // group's turn. Stopped and failed rounds are captured too: a member
        // may have edited before it was cut off.
        if round.checkpointed {
            self.capture_latest_turn_checkpoint_for(group_id);
            self.start_pending_checkpoint_captures(cx);
        }
        // A finished round has no provider event to drain the follow-up
        // queue, so the group drains its own — once its ending snapshot has
        // landed, so the next round's baseline cannot race it.
        if !round.stopped {
            if self.ending_checkpoint_pending(group_id) {
                self.defer_queue_drain(group_id);
            } else {
                self.drain_queued_message(group_id, cx);
            }
        }
        if let Some((title, body)) = task_notification {
            crate::platform::show_task_notification(
                &task_notification_tag(group_id),
                &title,
                &body,
            );
        }
        self.save();
        cx.notify();
    }

    /// Save the Edit Group form. Added members join from the next round;
    /// removed ones keep their session and replies. A removed member still
    /// waiting in the current round is skipped, and one replying is stopped
    /// with its partial reply dropped.
    pub(super) fn apply_group_edit(&mut self, edit: GroupEdit, cx: &mut Context<Self>) {
        let GroupEdit {
            group_id,
            name,
            members: edited,
            reply_order,
            default_member,
        } = edit;
        let Some(group) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
        else {
            return;
        };
        let Some(spec) = group.group_chat.clone() else {
            return;
        };
        let (project_id, group_mode, previous_title) =
            (group.project_id, group.runtime_mode, group.title.clone());

        let mut keep = Vec::new();
        let mut added = Vec::new();
        for member in edited {
            match member {
                EditedMember::Existing(id) if spec.member(id).is_some() => keep.push(id),
                EditedMember::Existing(_) => {}
                EditedMember::New(agent) => {
                    let Some((member, session)) =
                        new_member_session(project_id, group_id, group_mode, spec.read_only, agent)
                    else {
                        continue;
                    };
                    keep.push(member.session_id);
                    added.push((member, session));
                }
            }
        }
        if keep.is_empty() || keep.len() > MAX_GROUP_MEMBERS {
            return;
        }
        let left: Vec<GroupMember> = spec
            .active_members()
            .filter(|member| !keep.contains(&member.session_id))
            .cloned()
            .collect();
        // Brought back from removed, or new: both announce themselves.
        let joined: Vec<Uuid> = keep
            .iter()
            .copied()
            .filter(|id| spec.member(*id).is_none_or(|member| member.removed))
            .collect();

        let mut members = spec.members.clone();
        members.extend(added.iter().map(|(member, _)| member.clone()));
        let roster = edited_roster(members, &keep);
        let mut notices: Vec<Message> = left
            .iter()
            .map(|member| membership_notice(member, GroupMembershipEvent::Left))
            .collect();
        notices.extend(
            joined
                .iter()
                .filter_map(|id| roster.iter().find(|member| member.session_id == *id))
                .map(|member| {
                    membership_notice(
                        member,
                        GroupMembershipEvent::Joined {
                            description: member.agent.description.trim().to_owned(),
                        },
                    )
                }),
        );
        let default_reply = match default_member.and_then(|index| keep.get(index)) {
            Some(id) => GroupDefaultReply::Member(*id),
            None => GroupDefaultReply::All,
        };
        let title = match name.trim() {
            "" => roster
                .iter()
                .filter(|member| !member.removed)
                .map(GroupMember::name)
                .collect::<Vec<_>>()
                .join(", "),
            title => title.to_owned(),
        };

        let changed = previous_title != title
            || spec.members != roster
            || spec.reply_order != reply_order
            || spec.default_reply != default_reply
            || !notices.is_empty();
        if !changed {
            return;
        }

        for (_, session) in added {
            self.state.push_session(session);
        }
        if let Some(group) = self.state.session_mut(group_id) {
            if let Some(spec) = group.group_chat.as_mut() {
                spec.members = roster;
                spec.reply_order = reply_order;
                spec.default_reply = default_reply;
            }
            group.set_title(title);
            group.messages.extend(notices);
            group.updated_at = unix_time();
        }
        self.invalidate_group_index();
        // A member brought back runs under the group's current access and settings.
        for id in &joined {
            self.sync_group_member_runtime_settings(group_id, *id, cx);
        }

        // The current round skips members who left, and stops those replying.
        let mut stop = Vec::new();
        if let Some(round) = self.group_chat.rounds.get_mut(&group_id) {
            let left_ids: Vec<Uuid> = left.iter().map(|member| member.session_id).collect();
            round.waiting.retain(|id| !left_ids.contains(id));
            stop.extend(
                round
                    .live
                    .iter()
                    .copied()
                    .filter(|id| left_ids.contains(id)),
            );
        }
        // A staged message to a member who left has no one to answer it: drop
        // its choice of member, and its reply.
        let has_left = |id: Uuid| left.iter().any(|member| member.session_id == id);
        if self
            .group_chat
            .routes
            .get(&group_id)
            .and_then(GroupRoute::member)
            .is_some_and(has_left)
        {
            self.update_group_route(group_id, |route| route.answer = None);
        }
        if self
            .group_chat
            .reply_targets
            .get(&group_id)
            .is_some_and(|reply| has_left(reply.member_session_id))
        {
            self.group_chat.reply_targets.remove(&group_id);
        }
        for removed_member in &left {
            let member_id = removed_member.session_id;
            self.host_tools
                .allowed_origins
                .retain(|(caller, _)| *caller != member_id);
            self.cancel_host_tools_for_caller(
                member_id,
                host_tools::CancelDisposition::ReplyError {
                    code: "not_attached",
                    message: "Member removed from group",
                },
            );
            let effects = self.right_panel.update(cx, |panel, cx| {
                panel.revoke_caller_grants(member_id, cx);
                let mut effects = panel.close_agent_tabs_for_caller(member_id, cx);
                effects.merge(panel.detach_agent_terminals_for_caller(member_id, cx));
                effects
            });
            self.apply_right_panel_effects(effects, cx);
        }
        for member in stop {
            self.cancel_session_turn(member, cx);
        }
        if self.state.selected_session == Some(group_id) {
            self.sync_transcript_rows();
            self.remeasure_transcript_tail();
        }
        self.reconcile_group_rounds(cx);
        self.save();
        cx.notify();
    }

    /// Stop a group's round: nobody else starts, and live members stop.
    pub(super) fn stop_group_round(&mut self, group_id: Uuid, cx: &mut Context<Self>) {
        let Some(round) = self.group_chat.rounds.get_mut(&group_id) else {
            // A busy group without a round lost it to a quit: settle it.
            self.interrupt_stale_group(group_id);
            cx.notify();
            return;
        };
        round.stopped = true;
        round.waiting.clear();
        let live = round.live.clone();
        for member in live {
            self.cancel_session_turn(member, cx);
        }
        self.reconcile_group_rounds(cx);
    }

    /// A group restored busy has no round to settle it: the round was lost
    /// with the app, and its members were interrupted as orphaned runtimes.
    pub(super) fn interrupt_stale_group(&mut self, group_id: Uuid) {
        // A group rewinding an edited message is busy without a round, and has
        // no safe interrupt.
        if self.group_chat.rounds.contains_key(&group_id)
            || self.submission_preparations.contains(&group_id)
        {
            return;
        }
        let Some(group) = self.state.session_mut(group_id) else {
            return;
        };
        if !group.is_group() {
            return;
        }
        if group.status.is_busy() {
            group.status = SessionStatus::Idle;
        }
        if group.active_turn_id().is_some() {
            group.finish_active_turn(TurnStatus::Interrupted);
        }
    }

    /// The access mode `member` runs under and whether it is read-only:
    /// a read & write member takes the group's access when its provider can
    /// run it, and is read-only otherwise.
    fn member_access(group: &AgentSession, member: Uuid) -> Option<(RuntimeMode, bool)> {
        let spec = group.group_chat.as_ref()?;
        let member = spec.member(member)?;
        let provider = member.agent.provider?;
        Some(subagents::subagent_access(
            spec.read_only || !member.writer,
            provider,
            group.runtime_mode,
        ))
    }

    /// Whether `project_id` is a "No project" scratch workspace.
    fn project_is_projectless(&self, project_id: Uuid) -> bool {
        self.state
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .is_some_and(Project::is_projectless)
    }

    /// Whether `member` would edit the workspace if it started now.
    fn member_is_writable(&self, group_id: Uuid, member: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
            .and_then(|group| Self::member_access(group, member))
            .is_some_and(|(_, read_only)| !read_only)
    }

    /// The group composer's access picker: what its read & write members run
    /// under, or `None` to keep every member read-only. Never remembered as
    /// the default for new tasks.
    pub(super) fn set_group_access_mode(
        &mut self,
        group_id: Uuid,
        mode: Option<RuntimeMode>,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self
            .state
            .session_mut(group_id)
            .filter(|group| group.is_group())
        else {
            return;
        };
        let Some(spec) = group.group_chat.as_mut() else {
            return;
        };
        let read_only = mode.is_none();
        let mode = mode.unwrap_or(group.runtime_mode);
        if spec.read_only == read_only && group.runtime_mode == mode {
            return;
        }
        spec.read_only = read_only;
        let previous_mode = std::mem::replace(&mut group.runtime_mode, mode);
        for member in self.group_member_ids_for(group_id) {
            self.withdraw_terminal_write_trust_if_tightened(member, previous_mode, mode);
            if read_only {
                self.host_tools.withdraw_terminal_write_trust(member);
                self.cancel_host_tool_writes_for_caller(
                    member,
                    host_tools::CancelDisposition::ReplyError {
                        code: "read_only_mode",
                        message: "Group switched to read-only mode",
                    },
                );
            } else {
                self.cancel_host_tool_writes_for_caller(
                    member,
                    host_tools::CancelDisposition::ReplyError {
                        code: "cancelled",
                        message: "Group access mode changed",
                    },
                );
            }
            self.sync_group_member_runtime_settings(group_id, member, cx);
        }
        self.save();
        cx.notify();
    }

    /// Auto-sync active members across all groups after an agent is edited in
    /// Settings → Subagents. Disabling or deleting an agent leaves existing
    /// groups intact; renames apply unless the group already has a member with
    /// the new name.
    pub(super) fn sync_group_members_for_agent_settings(
        &mut self,
        renamed: Option<(&str, &str)>,
        cx: &mut Context<Self>,
    ) {
        let agents = self.state.subagents.clone();
        let mut updated_members: Vec<(Uuid, Uuid)> = Vec::new();
        for session in &mut self.state.sessions {
            let group_id = session.id;
            let Some(spec) = session.group_chat.as_mut() else {
                continue;
            };
            let active_names: Vec<String> = spec
                .active_members()
                .map(|member| member.name().to_owned())
                .collect();
            for member in &mut spec.members {
                if member.removed {
                    continue;
                }
                let (target_agent, allow_rename) = match renamed {
                    Some((old_name, new_name)) if member.name() == old_name => {
                        let collides = old_name != new_name
                            && active_names.iter().any(|name| name == new_name);
                        (
                            agents.iter().find(|agent| agent.name == new_name),
                            !collides,
                        )
                    }
                    _ => (
                        agents.iter().find(|agent| agent.name == member.name()),
                        false,
                    ),
                };
                if let Some(agent) = target_agent
                    && sync_member_from_agent(member, agent, allow_rename)
                {
                    updated_members.push((group_id, member.session_id));
                }
            }
        }
        for (group_id, member_id) in updated_members {
            self.sync_group_member_runtime_settings(group_id, member_id, cx);
        }
    }

    /// Bring a member session and its runtime in line with its group spec:
    /// provider, model, effort, access mode, read-only policy, and display
    /// name. Changes that require a relaunch (provider switch or read-only
    /// change) or touch hydrated session detail wait until the member is idle
    /// and loaded, and are re-applied right before its next turn starts.
    fn sync_group_member_runtime_settings(
        &mut self,
        group_id: Uuid,
        member_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
        else {
            return;
        };
        let Some(definition) = group
            .group_chat
            .as_ref()
            .and_then(|spec| spec.member(member_id))
            .cloned()
        else {
            return;
        };
        let Some(provider) = definition.agent.provider else {
            return;
        };
        let Some((mode, read_only)) = Self::member_access(group, member_id) else {
            return;
        };
        let busy = self.member_is_busy(member_id);
        let (loaded, provider_changed) = {
            let Some(member) = self.state.session_mut(member_id) else {
                return;
            };
            if let Some(origin) = member.group_member.as_mut()
                && origin.name != definition.agent.name
            {
                origin.name = definition.agent.name.clone();
                member.set_title(&definition.agent.name);
            }
            (member.detail_loaded, member.provider != provider)
        };
        if !loaded || busy {
            return;
        }
        if provider_changed {
            // A provider cursor cannot cross providers; catch up on the new
            // provider from the group delta.
            self.reset_member_thread(member_id);
            if let Some(member) = self.state.session_mut(member_id) {
                member.provider = provider;
                member.model = definition.agent.model;
                member.reasoning_effort = definition.agent.reasoning_effort;
                member.runtime_mode = mode;
                if let Some(origin) = member.group_member.as_mut() {
                    origin.read_only = read_only;
                }
            }
            return;
        }
        let Some(member) = self.state.session_mut(member_id) else {
            return;
        };
        let Some(origin) = member.group_member.as_mut() else {
            return;
        };
        let launch_changed = origin.read_only != read_only;
        let options_changed = member.model != definition.agent.model
            || member.reasoning_effort != definition.agent.reasoning_effort
            || member.runtime_mode != mode;
        origin.read_only = read_only;
        member.model = definition.agent.model;
        member.reasoning_effort = definition.agent.reasoning_effort;
        member.runtime_mode = mode;
        if launch_changed {
            self.reset_session_runtime(member_id);
        } else if options_changed {
            self.apply_session_options(member_id, cx);
        }
    }

    /// The main composer says how to address a group while one is selected.
    pub(super) fn sync_group_composer_placeholder(&self, group: bool, cx: &mut App) {
        if self.group_chat.group_placeholder.get() == group {
            return;
        }
        self.group_chat.group_placeholder.set(group);
        let placeholder = if group {
            tr!("group.composer_placeholder")
        } else {
            tr!("input.do_anything")
        };
        self.composer
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
    }

    /// Make the selected group's next message answer `message_id`, a
    /// member's settled reply, so only that member responds to it.
    pub(super) fn reply_to_group_message(
        &mut self,
        message_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self.selected_session().filter(|session| session.is_group()) else {
            return;
        };
        let group_id = group.id;
        let Some(reply) = group
            .messages
            .iter()
            .rev()
            .find(|message| message.id == message_id)
            .and_then(MessageReply::to)
        else {
            return;
        };
        // A member that left answers nobody.
        if self.member_is_removed(group_id, reply.member_session_id) {
            return;
        }
        // The member replied to answers, not one chosen for an earlier draft.
        self.update_group_route(group_id, |route| route.answer = None);
        self.group_chat.reply_targets.insert(group_id, reply);
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn update_group_route(&mut self, group_id: Uuid, update: impl FnOnce(&mut GroupRoute)) {
        let mut route = self.group_chat.routes.remove(&group_id).unwrap_or_default();
        update(&mut route);
        if !route.is_empty() {
            self.group_chat.routes.insert(group_id, route);
        }
    }

    /// Who the composer's message would go to under `route`.
    fn composer_recipients(
        &self,
        group: &AgentSession,
        route: Option<&GroupRoute>,
        cx: &App,
    ) -> Vec<Uuid> {
        let composer = self.composer.read(cx);
        group.group_chat.as_ref().map_or_else(Vec::new, |spec| {
            spec.routed_members(
                composer.content(cx),
                composer.atoms(cx),
                self.group_chat.reply_targets.get(&group.id),
                route,
            )
        })
    }

    /// Choose who answers the next message only. A choice that changes
    /// nothing is not kept, so the group's settings still apply to it.
    fn choose_group_answer(
        &mut self,
        group_id: Uuid,
        answer: GroupDefaultReply,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self
            .selected_session()
            .filter(|session| session.id == group_id)
        else {
            return;
        };
        let chosen = GroupRoute {
            answer: Some(answer),
            order: None,
        };
        let changes = self.composer_recipients(group, Some(&chosen), cx)
            != self.composer_recipients(group, None, cx);
        self.update_group_route(group_id, |route| route.answer = changes.then_some(answer));
        cx.notify();
    }

    fn choose_group_order(
        &mut self,
        group_id: Uuid,
        order: GroupReplyOrder,
        cx: &mut Context<Self>,
    ) {
        let default = self
            .selected_session()
            .filter(|session| session.id == group_id)
            .and_then(|session| session.group_chat.as_ref())
            .map(|spec| spec.reply_order);
        self.update_group_route(group_id, |route| {
            route.order = (default != Some(order)).then_some(order);
        });
        cx.notify();
    }

    /// Whether the failed member reply `message` in `group` can be asked
    /// again now: it answers the group's latest turn, which the user opened,
    /// and neither the group nor its member is busy.
    pub(super) fn group_member_retry_available(
        &self,
        group: &AgentSession,
        message: &Message,
    ) -> bool {
        let Some(speaker) = message
            .speaker
            .as_ref()
            .filter(|_| message.error.is_some() && message.role == MessageRole::Assistant)
        else {
            return false;
        };
        let member = speaker.member_session_id;
        let latest_turn = group.turns.last().map(|turn| turn.id);
        message.turn_id.is_some()
            && message.turn_id == latest_turn
            && matches!(group.status, SessionStatus::Idle | SessionStatus::Failed)
            && !self.group_chat.rounds.contains_key(&group.id)
            && !self.ending_checkpoint_pending(group.id)
            && !self.member_is_removed(group.id, member)
            && !self.member_is_busy(member)
            && self.state.sessions.iter().any(|session| session.id == member)
            // Only retry replies belonging to a user-initiated turn.
            && group.messages.iter().rev().any(|other| {
                other.role == MessageRole::User && other.turn_id == message.turn_id
            })
    }

    /// Ask the member behind the failed reply `message_id` again, alone, in
    /// the selected group's latest turn. The failure gives way to the new
    /// reply, which lands at the end of the turn when it settles.
    pub(super) fn retry_group_member_reply(&mut self, message_id: Uuid, cx: &mut Context<Self>) {
        let Some(group) = self.selected_session().filter(|session| session.is_group()) else {
            return;
        };
        let group_id = group.id;
        let Some(index) = group
            .messages
            .iter()
            .rposition(|message| message.id == message_id)
        else {
            return;
        };
        let message = &group.messages[index];
        if !self.group_member_retry_available(group, message) {
            return;
        }
        let (Some(speaker), Some(spec), Some(turn)) = (
            message.speaker.as_ref(),
            group.group_chat.as_ref(),
            group.turns.last(),
        ) else {
            return;
        };
        let member_id = speaker.member_session_id;
        let turn_id = turn.id;
        let turn_started_at = turn.started_at;
        let order = spec.reply_order;
        let projectless = self.project_is_projectless(group.project_id);
        let checkpointed =
            !projectless && spec.member(member_id).is_some_and(|member| member.writer);
        let previous_id = caught_up_through(&group.messages[..index]);
        let question =
            group.messages.iter().rev().find(|message| {
                message.role == MessageRole::User && message.turn_id == Some(turn_id)
            });
        // A member that never got its prompt still answers independently.
        let boundary = question
            .filter(|_| order == GroupReplyOrder::Parallel)
            .map(|message| message.id);
        let attachments = question
            .map(|message| message.attachments.clone())
            .unwrap_or_default();
        // The prompt the failed turn sent, when the member got that far.
        let resend = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == member_id)
            .and_then(|member| {
                member
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == MessageRole::User)
            })
            .filter(|message| message.created_at >= turn_started_at)
            .map(|message| ComposerSubmission {
                prompt: message.content.clone(),
                display_content: message.display_content.clone(),
                attachments: message.attachments.clone(),
                tokens: message.tokens.clone(),
                reply_to: None,
                route: None,
            });
        // Members caught up through the failed reply stay caught up through
        // what preceded it, so removing it neither hides nor repeats anything
        // in their next catch-up.
        let caught_up_through_failure: Vec<Uuid> = self
            .state
            .sessions
            .iter()
            .filter(|session| {
                session
                    .group_member
                    .as_ref()
                    .is_some_and(|origin| origin.seen_through == Some(message_id))
            })
            .map(|session| session.id)
            .collect();
        let previous_kinds = self.snapshot_selected_transcript_rows(group_id);
        for member in caught_up_through_failure {
            if let Some(origin) = self
                .state
                .session_mut(member)
                .and_then(|session| session.group_member.as_mut())
            {
                origin.seen_through = previous_id;
            }
        }
        if let Some(group) = self.state.session_mut(group_id) {
            group.messages.remove(index);
            group.status = SessionStatus::Working;
            if let Some(turn) = group.turns.last_mut() {
                turn.status = TurnStatus::Running;
                turn.completed_at = None;
            }
            group.updated_at = unix_time();
        }
        self.expanded_error_details.remove(&message_id);
        self.group_chat.rounds.insert(
            group_id,
            ActiveRound {
                turn_id,
                waiting: VecDeque::from([member_id]),
                live: Vec::new(),
                started_after: HashMap::new(),
                order,
                boundary,
                attachments,
                stopped: false,
                checkpointed,
                baseline_pending: false,
                serialize_writers: !projectless,
                retry: Some(MemberRetry {
                    resend,
                    outcome: None,
                }),
            },
        );
        if let Some(previous_kinds) = previous_kinds.as_deref() {
            self.splice_transcript_rows_after_visibility_change(previous_kinds);
        }
        self.advance_group_round(group_id, cx);
        self.save();
        cx.notify();
    }

    /// Drop the selected group's staged reply and return focus to the
    /// composer, whose next message goes to the group as usual. Returns
    /// whether there was a reply to drop.
    pub(super) fn cancel_selected_group_reply(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(group_id) = self
            .selected_session()
            .filter(|session| session.is_group())
            .map(|session| session.id)
        else {
            return false;
        };
        if self.group_chat.reply_targets.remove(&group_id).is_none() {
            return false;
        }
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
        true
    }

    /// The reply the selected group's composer is answering, consumed by the
    /// message being sent.
    pub(super) fn take_group_reply_target(&mut self) -> Option<MessageReply> {
        let group_id = self
            .selected_session()
            .filter(|session| session.is_group())?
            .id;
        self.group_chat.reply_targets.remove(&group_id)
    }

    /// The selected group's choice of who answers, consumed by the message
    /// being sent.
    pub(super) fn take_group_route(&mut self) -> Option<GroupRoute> {
        let group_id = self
            .selected_session()
            .filter(|session| session.is_group())?
            .id;
        self.group_chat.routes.remove(&group_id)
    }

    /// Make the selected group's staged reply and choice of who answers match
    /// a message restored to the composer. Whatever names a member that has
    /// since left is dropped.
    pub(super) fn restore_group_reply_target(
        &mut self,
        reply: Option<MessageReply>,
        route: Option<GroupRoute>,
    ) {
        let Some(group_id) = self
            .selected_session()
            .filter(|session| session.is_group())
            .map(|session| session.id)
        else {
            return;
        };
        let mut route = route.unwrap_or_default();
        if route
            .member()
            .is_some_and(|member| self.member_is_removed(group_id, member))
        {
            route.answer = None;
        }
        self.update_group_route(group_id, |staged| *staged = route);
        match reply.filter(|reply| !self.member_is_removed(group_id, reply.member_session_id)) {
            Some(reply) => {
                self.group_chat.reply_targets.insert(group_id, reply);
            }
            None => {
                self.group_chat.reply_targets.remove(&group_id);
            }
        }
    }

    /// The "Replying to …" row above the selected group's composer field.
    pub(super) fn render_group_reply_target(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let group_id = self
            .selected_session()
            .filter(|session| session.is_group())?
            .id;
        let reply = self.group_chat.reply_targets.get(&group_id)?;
        let theme = Theme::current(cx);
        let cancel = div()
            .id("group-reply-cancel")
            .size(px(20.0))
            .flex_none()
            .tab_index(0)
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .hover(|element| element.bg(theme.overlay_strong))
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .child(icon("icons/x.svg", 10.0, theme.text_tertiary))
            .tooltip(Tooltip::text(tr!("group.cancel_reply")))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.cancel_selected_group_reply(window, cx);
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space" | "escape")
                {
                    this.cancel_selected_group_reply(window, cx);
                    cx.stop_propagation();
                }
            }));
        Some(
            div()
                .px(px(14.0))
                .pb(px(8.0))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .h(px(30.0))
                        .pl(px(10.0))
                        .pr(px(5.0))
                        .rounded(px(8.0))
                        .bg(theme.overlay)
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(16.0))
                        .child(icon("icons/ant/reply.svg", 12.0, theme.text_secondary))
                        .child(
                            div()
                                .flex_none()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(tr!("group.replying_to", name = reply.name)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(theme.text_tertiary)
                                .child(reply.excerpt.clone()),
                        )
                        .child(cancel),
                )
                .into_any_element(),
        )
    }

    /// Who the message being written goes to, and in what order they answer:
    /// what its mentions, its reply target and the group's settings come to.
    /// The menu changes either for this message only. A group of one has
    /// nothing to choose.
    pub(super) fn render_group_route_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let group = self
            .selected_session()
            .filter(|session| session.is_group())?;
        let group_id = group.id;
        let spec = group.group_chat.as_ref()?;
        let members: Vec<(Uuid, String)> = spec
            .active_members()
            .map(|member| (member.session_id, member.name().to_owned()))
            .collect();
        if members.len() < 2 {
            return None;
        }
        let route = self.group_chat.routes.get(&group_id);
        let recipients = self.composer_recipients(group, route, cx);
        let order = route
            .and_then(|route| route.order)
            .unwrap_or(spec.reply_order);
        let everyone = recipients.len() == members.len();
        let overridden = route.is_some();
        let summary = route_summary(&members, &recipients, order);
        let theme = Theme::current(cx);
        let handle = self.menu_handle("group-route", cx);
        let chip = MenuChip::new("group-route")
            .icon("icons/ant/messages.svg", theme.text_tertiary)
            .label(if overridden {
                tr!("group.route_this_message", route = summary)
            } else {
                summary
            })
            .selected(handle.is_open())
            .min_w_0();
        let weak = cx.entity().downgrade();
        let menu = dropdown_menu(
            chip,
            "group-route-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |_| {
                let answer = |label: String, answer: GroupDefaultReply, selected: bool| {
                    let weak = weak.clone();
                    MenuItem::new(label, move |_, cx| {
                        let _ = weak.update(cx, |raku, cx| {
                            raku.choose_group_answer(group_id, answer, cx);
                        });
                    })
                    .selected(selected)
                };
                let mut items = vec![
                    MenuItem::Header(tr!("group.route_who").into()),
                    answer(
                        tr!("group.route_everyone"),
                        GroupDefaultReply::All,
                        everyone,
                    ),
                ];
                items.extend(members.iter().map(|(id, name)| {
                    answer(
                        name.clone(),
                        GroupDefaultReply::Member(*id),
                        recipients.as_slice() == [*id],
                    )
                }));
                items.push(MenuItem::Separator);
                items.push(MenuItem::Header(tr!("group.order_label").into()));
                items.extend(
                    [GroupReplyOrder::Parallel, GroupReplyOrder::InTurn].map(|option| {
                        let weak = weak.clone();
                        MenuItem::new(order_label(option), move |_, cx| {
                            let _ = weak.update(cx, |raku, cx| {
                                raku.choose_group_order(group_id, option, cx);
                            });
                        })
                        .selected(option == order)
                    }),
                );
                items
            },
        );
        Some(
            div()
                .id("group-route-control")
                .min_w_0()
                .tooltip(Tooltip::text(tr!("group.route_tooltip")))
                .child(menu)
                .into_any_element(),
        )
    }

    /// Where a task's model picker sits, a group's composer says whether its
    /// members can change the project. With read & write members it carries
    /// the access picker they run under, which can also keep them read-only.
    pub(super) fn render_group_composer_note(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let Some(group) = self.selected_session() else {
            return div().into_any_element();
        };
        let spec = group.group_chat.as_ref();
        let writers = spec.map_or(0, |spec| {
            spec.active_members().filter(|member| member.writer).count()
        });
        let read_only = spec.is_some_and(|spec| spec.read_only);
        let note = |label: String| {
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(4.0))
                .text_color(theme.text_tertiary)
                .child(icon("icons/ant/users.svg", 12.0, theme.text_tertiary))
                .child(label)
        };
        if writers == 0 {
            return note(tr!("group.read_only")).into_any_element();
        }
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .when(!read_only, |row| {
                row.child(note(tr!("group.can_edit", count = writers)))
            })
            .child(self.render_group_access_control(group.id, group.runtime_mode, read_only, cx))
            .into_any_element()
    }

    /// The group's access picker: Read-only, or the mode its read & write
    /// members run under. Every mode is listed, since members may run on
    /// different providers; one that can't run the mode reads instead.
    fn render_group_access_control(
        &self,
        group_id: Uuid,
        mode: RuntimeMode,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let (chip_icon, label) = if read_only {
            (READ_ONLY_ICON, tr!("group.read_only"))
        } else {
            (mode.icon(), mode.label())
        };
        let full_access = !read_only && mode == RuntimeMode::FullAccess;
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle("group-access", cx);
        let chip = MenuChip::new("group-access")
            .icon(
                chip_icon,
                if full_access {
                    theme.warning
                } else {
                    theme.text_tertiary
                },
            )
            .label(label)
            .when(full_access, |chip| chip.label_color(theme.warning))
            .caret(false)
            .selected(handle.is_open());
        dropdown_menu(
            chip,
            "group-access-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |_| {
                std::iter::once(None)
                    .chain(RuntimeMode::ACCESS_OPTIONS.iter().copied().map(Some))
                    .map(|option| {
                        let weak = weak.clone();
                        let selected = match option {
                            None => read_only,
                            Some(option) => !read_only && option == mode,
                        };
                        MenuItem::custom(move |_, _| match option {
                            None => composer::access_option_row(
                                &theme,
                                READ_ONLY_ICON,
                                tr!("group.read_only"),
                                tr!("group.read_only_description"),
                                selected,
                                false,
                            ),
                            Some(option) => composer::access_option_row(
                                &theme,
                                option.icon(),
                                option.label(),
                                option.description(),
                                selected,
                                option == RuntimeMode::FullAccess,
                            ),
                        })
                        .on_click(move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_group_access_mode(group_id, option, cx);
                            });
                        })
                    })
                    .collect()
            },
        )
        .into_any_element()
    }

    /// The pencil beside a selected group's title: opens the Edit Group form.
    /// Always shown, not only on hover, and reachable by Tab.
    pub(super) fn render_group_edit_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let group_id = self
            .selected_session()
            .filter(|session| session.is_group())?
            .id;
        let theme = Theme::current(cx);
        let focus = self.transcript_control_focus("group-edit", cx);
        Some(
            div()
                .id("group-edit-button")
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                // The hit area extends past the 14px glyph.
                .size(px(24.0))
                .flex_none()
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_default()
                .hover(|style| style.bg(theme.overlay))
                .active(|style| style.bg(theme.overlay_strong))
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .child(icon("icons/pencil.svg", 14.0, theme.text_secondary))
                .tooltip(Tooltip::text(tr!("group.edit_button")))
                // The title sits in a window drag region.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_activation(cx, move |raku, window, cx| {
                    raku.open_group_edit_dialog(group_id, window, cx);
                })
                .into_any_element(),
        )
    }

    /// The header button for a selected group: opens a menu of its members
    /// and, during a round, where each stands. Choosing
    /// a member opens its transcript in the right panel.
    pub(super) fn render_group_members_trigger(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let group = self
            .selected_session()
            .filter(|session| session.is_group())?;
        let group_id = group.id;
        let theme = Theme::current(cx);
        let handle = self.menu_handle("group-members-menu", cx);
        let open = handle.is_open();
        let trigger = div()
            .id("group-members-trigger")
            .size(px(28.0))
            .rounded(px(7.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .when(!open, |style| style.hover(|style| style.bg(theme.overlay)))
            .when(open, |style| style.bg(theme.overlay_strong))
            .child(icon("icons/ant/users.svg", 20.0, theme.text))
            .tooltip(Tooltip::text(tr!("group.members_button")));
        let weak = cx.entity().downgrade();
        Some(crate::ui::menu::dropdown_menu(
            trigger,
            "group-members-dropdown",
            &handle,
            MenuAlign::BelowRight,
            move |cx| {
                let Some(raku) = weak.upgrade() else {
                    return Vec::new();
                };
                let rows = raku.read(cx).group_member_rows(group_id);
                let mut items = vec![MenuItem::Header(tr!("group.members_label").into())];
                for (index, (member_id, name)) in rows.into_iter().enumerate() {
                    let status_weak = weak.clone();
                    let open_weak = weak.clone();
                    items.push(
                        MenuItem::custom(move |_, cx| {
                            // Read live so the status keeps up while open.
                            let status = status_weak.upgrade().and_then(|raku| {
                                raku.read(cx).member_round_status(group_id, member_id)
                            });
                            render_group_member_row(&name, status, cx)
                        })
                        // Clear of the "Members" caption, outside the highlight.
                        .margin_top(if index == 0 { 4.0 } else { 0.0 })
                        .on_click(move |window, cx| {
                            let _ = open_weak.update(cx, |raku, cx| {
                                raku.open_side_chat(member_id, window, cx);
                            });
                        }),
                    );
                }
                items
            },
        ))
    }

    /// What the members menu shows for each member still in `group_id`.
    fn group_member_rows(&self, group_id: Uuid) -> Vec<(Uuid, String)> {
        let Some(spec) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == group_id)
            .and_then(|session| session.group_chat.as_ref())
        else {
            return Vec::new();
        };
        spec.active_members()
            .map(|member| (member.session_id, member.name().to_owned()))
            .collect()
    }

    /// Forget a deleted group's round and close any open edit dialog for it.
    pub(super) fn forget_group(&mut self, group_id: Uuid) {
        self.group_chat.rounds.remove(&group_id);
        self.group_chat.reply_targets.remove(&group_id);
        self.group_chat.routes.remove(&group_id);
        if self
            .group_chat
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.is_editing(group_id))
        {
            self.group_chat.dialog = None;
        }
        self.invalidate_group_index();
    }
}

/// Compact status badge pairing an icon with a word (never color alone).
pub(super) fn render_member_round_status(status: MemberRoundStatus, cx: &mut App) -> AnyElement {
    let theme = Theme::current(cx);
    let (status_icon, word) = match status {
        MemberRoundStatus::Replying => (
            pulse_dot(6.0, theme.working()),
            tr!("group.status_replying"),
        ),
        MemberRoundStatus::Waiting => (
            icon("icons/hourglass-bold.svg", 10.0, theme.text_tertiary).into_any_element(),
            tr!("group.status_waiting"),
        ),
        MemberRoundStatus::NeedsApproval => (
            icon("icons/alert-bold.svg", 10.0, theme.warning).into_any_element(),
            tr!("group.status_needs_approval"),
        ),
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.0))
        .text_size(sp(11.5))
        .text_color(theme.text_tertiary)
        .child(status_icon)
        .child(word)
        .into_any_element()
}

fn render_group_member_row(
    name: &str,
    status: Option<MemberRoundStatus>,
    cx: &mut App,
) -> AnyElement {
    let theme = Theme::current(cx);
    div()
        .min_w(px(220.0))
        .max_w(px(320.0))
        .py(px(4.0))
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(sp(14.0))
                .line_height(sp(19.0))
                .text_color(theme.text)
                .child(SharedString::from(name.to_owned())),
        )
        // Status pairs an icon with a word, never color alone.
        .when_some(status, |element, status| {
            element.child(render_member_round_status(status, cx))
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member_with_turn(status: TurnStatus, reply: Option<&str>) -> AgentSession {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        session.begin_turn("<group from=\"user\">hi</group>");
        if let Some(reply) = reply {
            session.push_message(MessageRole::Assistant, reply);
        }
        session.finish_active_turn(status);
        session
    }

    #[test]
    fn a_read_and_write_member_takes_the_groups_access_only_when_its_provider_can() {
        let mut group = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        group.runtime_mode = RuntimeMode::Ask;
        let member = |name: &str, read_only: bool, provider: ProviderKind| {
            let agent = SubagentDefinition {
                name: name.into(),
                provider: Some(provider),
                read_only,
                ..SubagentDefinition::builtins().remove(0)
            };
            GroupMember {
                session_id: Uuid::new_v4(),
                writer: !agent.read_only,
                agent,
                removed: false,
                instructions_updated: false,
            }
        };
        let writer = member("writer", false, ProviderKind::Claude);
        let pi_writer = member("pi-writer", false, ProviderKind::Pi);
        let reader = member("reader", true, ProviderKind::Claude);
        let ids = [writer.session_id, pi_writer.session_id, reader.session_id];
        group.group_chat = Some(GroupSpec {
            members: vec![writer, pi_writer, reader],
            ..GroupSpec::default()
        });

        assert_eq!(
            Raku::member_access(&group, ids[0]),
            Some((RuntimeMode::Ask, false))
        );
        // Pi runs only Full access, so under Ask it reads instead of
        // running wider than the group allows.
        assert_eq!(
            Raku::member_access(&group, ids[1]).map(|(_, ro)| ro),
            Some(true)
        );
        assert_eq!(
            Raku::member_access(&group, ids[2]).map(|(_, ro)| ro),
            Some(true)
        );

        group.runtime_mode = RuntimeMode::FullAccess;
        assert_eq!(
            Raku::member_access(&group, ids[1]),
            Some((RuntimeMode::FullAccess, false))
        );

        // A read-only group keeps every member reading.
        group.group_chat.as_mut().unwrap().read_only = true;
        for id in ids {
            assert_eq!(
                Raku::member_access(&group, id).map(|(_, ro)| ro),
                Some(true)
            );
        }
    }

    #[test]
    fn a_settled_round_shows_every_members_reply() {
        let mut group = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        let turn = group.begin_turn("What do you think?");
        for name in ["architect", "reviewer", "pi"] {
            let mut reply =
                Message::new_for_turn(MessageRole::Assistant, format!("{name} says"), turn);
            reply.speaker = Some(MessageSpeaker::member(Uuid::new_v4(), name));
            group.messages.push(reply);
        }
        group.finish_active_turn(TurnStatus::Completed);
        let (rows, _) = super::super::folded_transcript_rows(&group, &HashSet::new());
        let shown = rows
            .iter()
            .filter(|row| matches!(row, TranscriptRowKind::Message(_)))
            .count();
        assert_eq!(shown, 4, "the prompt and all three replies stay visible");
    }

    #[test]
    fn rewinding_a_round_resets_only_the_members_that_saw_it() {
        let member = GroupMember {
            session_id: Uuid::new_v4(),
            agent: SubagentDefinition::builtins().remove(0),
            writer: false,
            removed: false,
            instructions_updated: false,
        };
        let mut group = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        group.begin_turn("first");
        group.push_message(MessageRole::Assistant, "one");
        let after_first = caught_up_through(&group.messages);
        group.finish_active_turn(TurnStatus::Completed);
        group.begin_turn("second");
        // A notice landing mid-round stays when the round is rewound, so a
        // member that read it must not be marked as caught up through it.
        group
            .messages
            .push(membership_notice(&member, GroupMembershipEvent::Left));
        let after_second = caught_up_through(&group.messages);
        group.finish_active_turn(TurnStatus::Completed);
        group.truncate_after_turn(1);

        assert_eq!(group.messages.len(), 3, "the notice outlives its round");
        let saw_removed = |seen_through| {
            saw_removed_message(
                &group.messages,
                &GroupMemberOrigin {
                    group_session_id: group.id,
                    name: "explore".into(),
                    read_only: true,
                    seen_through,
                    needs_preamble: false,
                },
            )
        };
        assert!(saw_removed(after_second));
        assert!(!saw_removed(after_first));
        assert!(!saw_removed(None), "a member never asked has seen nothing");
    }

    fn round(order: GroupReplyOrder, waiting: &[Uuid]) -> ActiveRound {
        ActiveRound {
            turn_id: Uuid::new_v4(),
            waiting: waiting.iter().copied().collect(),
            live: Vec::new(),
            started_after: HashMap::new(),
            order,
            boundary: None,
            attachments: Vec::new(),
            stopped: false,
            checkpointed: true,
            baseline_pending: true,
            serialize_writers: true,
            retry: None,
        }
    }

    fn start_next(round: &mut ActiveRound, writable: impl Fn(Uuid) -> bool) -> Option<Uuid> {
        let index = round.next_to_start(writable)?;
        let member = round.waiting.remove(index)?;
        round.live.push(member);
        Some(member)
    }

    #[test]
    fn nobody_edits_before_the_rounds_baseline_lands() {
        let [writer, reader] = [Uuid::new_v4(), Uuid::new_v4()];
        let writable = |member: Uuid| member == writer;

        // In turn, nobody starts, so the reply order holds.
        let mut in_turn = round(GroupReplyOrder::InTurn, &[writer, reader]);
        assert_eq!(in_turn.next_to_start(writable), None);
        in_turn.baseline_pending = false;
        assert_eq!(in_turn.next_to_start(writable), Some(0));

        // In parallel, a reader may go ahead of the held writer.
        let mut parallel = round(GroupReplyOrder::Parallel, &[writer, reader]);
        assert_eq!(start_next(&mut parallel, writable), Some(reader));
        assert_eq!(parallel.next_to_start(writable), None);
        parallel.baseline_pending = false;
        assert_eq!(parallel.next_to_start(writable), Some(0));
    }

    #[test]
    fn serialized_parallel_rounds_run_one_writer_at_a_time_with_readers() {
        let [writer_a, writer_b, reader] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let writable = |member: Uuid| member == writer_a || member == writer_b;

        let mut parallel = round(GroupReplyOrder::Parallel, &[writer_a, writer_b, reader]);
        parallel.baseline_pending = false;
        parallel.serialize_writers = true;

        assert_eq!(start_next(&mut parallel, writable), Some(writer_a));
        // Second writer waits while `writer_a` is live, while `reader` can pass it.
        assert_eq!(start_next(&mut parallel, writable), Some(reader));
        assert_eq!(start_next(&mut parallel, writable), None);

        // Once `writer_a` finishes, `writer_b` starts.
        parallel.live.retain(|id| *id != writer_a);
        assert_eq!(start_next(&mut parallel, writable), Some(writer_b));
    }

    #[test]
    fn projectless_parallel_rounds_run_multiple_writers_up_to_concurrency_cap() {
        let writers: Vec<Uuid> = (0..=MAX_LIVE_GROUP_MEMBERS)
            .map(|_| Uuid::new_v4())
            .collect();
        let writable = |_: Uuid| true;

        let mut parallel = round(GroupReplyOrder::Parallel, &writers);
        parallel.checkpointed = false;
        parallel.baseline_pending = false;
        parallel.serialize_writers = false;

        let started: Vec<Uuid> = (0..MAX_LIVE_GROUP_MEMBERS)
            .filter_map(|_| start_next(&mut parallel, writable))
            .collect();
        assert_eq!(started, writers[..MAX_LIVE_GROUP_MEMBERS]);
        assert_eq!(
            start_next(&mut parallel, writable),
            None,
            "the 5th writer waits for a slot under MAX_LIVE_GROUP_MEMBERS"
        );

        parallel.live.remove(0);
        assert_eq!(
            start_next(&mut parallel, writable),
            Some(writers[MAX_LIVE_GROUP_MEMBERS])
        );
    }

    #[test]
    fn projectless_in_turn_rounds_still_run_writers_sequentially() {
        let [writer_a, writer_b] = [Uuid::new_v4(), Uuid::new_v4()];
        let writable = |_: Uuid| true;

        let mut in_turn = round(GroupReplyOrder::InTurn, &[writer_a, writer_b]);
        in_turn.checkpointed = false;
        in_turn.baseline_pending = false;
        in_turn.serialize_writers = false;

        assert_eq!(start_next(&mut in_turn, writable), Some(writer_a));
        assert_eq!(start_next(&mut in_turn, writable), None);

        in_turn.live.clear();
        assert_eq!(start_next(&mut in_turn, writable), Some(writer_b));
    }

    #[test]
    fn a_round_stopped_before_its_baseline_settles_after_it() {
        let mut stopped = round(GroupReplyOrder::InTurn, &[]);
        stopped.stopped = true;
        assert!(
            !stopped.is_done(),
            "the ending snapshot must not race the baseline"
        );
        stopped.baseline_pending = false;
        assert!(stopped.is_done());
    }

    #[test]
    fn a_route_reads_as_who_answers_and_how() {
        let members: Vec<(Uuid, String)> = ["architect", "reviewer", "pi"]
            .map(|name| (Uuid::new_v4(), name.to_owned()))
            .into();
        let ids: Vec<Uuid> = members.iter().map(|(id, _)| *id).collect();
        let summary =
            |recipients: &[Uuid]| route_summary(&members, recipients, GroupReplyOrder::InTurn);
        let in_turn = tr!("group.order_in_turn");
        assert_eq!(
            summary(&ids),
            format!("{} · {in_turn}", tr!("group.route_everyone"))
        );
        assert_eq!(
            summary(&ids[..2]),
            format!("{} · {in_turn}", tr!("group.route_count", count = 2))
        );
        assert_eq!(
            summary(&ids[1..2]),
            tr!("group.default_member", name = "reviewer"),
            "one member answers in no particular order"
        );
    }

    #[test]
    fn a_queued_message_keeps_and_names_who_it_goes_to() {
        let group_id = Uuid::new_v4();
        let agent = |name: &str| SubagentDefinition {
            name: name.into(),
            provider: Some(ProviderKind::Pi),
            ..SubagentDefinition::builtins().remove(0)
        };
        let [architect, reviewer] = ["architect", "reviewer"].map(|name| {
            new_member_session(
                Uuid::new_v4(),
                group_id,
                RuntimeMode::Ask,
                true,
                agent(name),
            )
            .unwrap()
            .0
        });
        let reviewer_id = reviewer.session_id;
        let mut reply = Message::new(MessageRole::Assistant, "Use a global");
        reply.speaker = Some(MessageSpeaker::member(architect.session_id, "architect"));
        let mut group = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        group.group_chat = Some(GroupSpec {
            members: vec![architect, reviewer],
            ..GroupSpec::default()
        });

        let submission = ComposerSubmission {
            reply_to: MessageReply::to(&reply),
            route: Some(GroupRoute {
                answer: Some(GroupDefaultReply::Member(reviewer_id)),
                order: Some(GroupReplyOrder::InTurn),
            }),
            ..ComposerSubmission::plain("Check it".into())
        };
        let queued: QueuedMessage = serde_json::from_str(
            &serde_json::to_string(&submission.into_queued_message()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            queued_group_recipient(&group, &queued).as_deref(),
            Some("reviewer"),
            "a chosen member is named, not the reply's author"
        );
        let restored = ComposerSubmission::from_queued_message(queued);
        assert_eq!(
            restored.route.and_then(|route| route.member()),
            Some(reviewer_id)
        );
        assert!(restored.reply_to.is_some());

        let plain = QueuedMessage::new("Hi");
        assert_eq!(queued_group_recipient(&group, &plain), None);
        let answer = QueuedMessage::new("Why?").with_reply_to(MessageReply::to(&reply));
        assert_eq!(
            queued_group_recipient(&group, &answer).as_deref(),
            Some("architect")
        );
        let asked = QueuedMessage::new("@reviewer agree?").with_reply_to(MessageReply::to(&reply));
        assert_eq!(
            queued_group_recipient(&group, &asked).as_deref(),
            Some("reviewer"),
            "a mention in a reply takes the author's place"
        );
    }

    #[test]
    fn a_member_reply_is_its_final_text_or_a_reason() {
        assert_eq!(
            member_reply(&member_with_turn(TurnStatus::Completed, Some(" Hello \n"))),
            Ok("Hello".to_owned())
        );
        assert!(member_reply(&member_with_turn(TurnStatus::Completed, None)).is_err());
        assert!(member_reply(&member_with_turn(TurnStatus::Interrupted, Some("par"))).is_err());
        assert!(member_reply(&AgentSession::new(Uuid::new_v4(), ProviderKind::Pi)).is_err());
    }

    #[test]
    fn edited_roster_keeps_order_marks_removed_and_revives_members() {
        let make = |name: &str, removed: bool| GroupMember {
            session_id: Uuid::new_v4(),
            agent: SubagentDefinition {
                name: name.into(),
                provider: Some(ProviderKind::Claude),
                ..SubagentDefinition::builtins().remove(0)
            },
            writer: false,
            removed,
            instructions_updated: false,
        };
        let a = make("a", false);
        let b = make("b", false);
        let c = make("c", true);
        let d = make("d", false);
        let ids = (a.session_id, b.session_id, c.session_id, d.session_id);

        let roster = edited_roster(vec![a, b, c, d], &[ids.1, ids.2, ids.3]);
        let summary: Vec<(Uuid, bool)> = roster
            .iter()
            .map(|member| (member.session_id, member.removed))
            .collect();
        assert_eq!(
            summary,
            vec![
                (ids.1, false),
                (ids.2, false),
                (ids.3, false),
                (ids.0, true)
            ]
        );
    }

    #[test]
    fn new_member_session_respects_group_read_only() {
        let agent = SubagentDefinition {
            name: "writer".into(),
            provider: Some(ProviderKind::Claude),
            read_only: false,
            ..SubagentDefinition::builtins().remove(0)
        };
        let (member_ro, session_ro) = new_member_session(
            Uuid::new_v4(),
            Uuid::new_v4(),
            RuntimeMode::Ask,
            true,
            agent.clone(),
        )
        .unwrap();
        assert!(member_ro.writer);
        assert!(session_ro.group_member.as_ref().unwrap().read_only);

        let (member_rw, session_rw) = new_member_session(
            Uuid::new_v4(),
            Uuid::new_v4(),
            RuntimeMode::Ask,
            false,
            agent,
        )
        .unwrap();
        assert!(member_rw.writer);
        assert!(!session_rw.group_member.as_ref().unwrap().read_only);
    }

    #[test]
    fn membership_notices_stay_visible_in_folded_transcript() {
        let mut group = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        let turn = group.begin_turn("Thoughts?");
        let architect = GroupMember {
            session_id: Uuid::new_v4(),
            agent: SubagentDefinition {
                name: "architect".into(),
                provider: Some(ProviderKind::Pi),
                ..SubagentDefinition::builtins().remove(0)
            },
            writer: false,
            removed: false,
            instructions_updated: false,
        };
        let mut reply = Message::new_for_turn(MessageRole::Assistant, "Looks good", turn);
        reply.speaker = Some(MessageSpeaker::member(
            architect.session_id,
            architect.name(),
        ));
        group.messages.push(reply);
        group.finish_active_turn(TurnStatus::Completed);
        group
            .messages
            .push(membership_notice(&architect, GroupMembershipEvent::Left));
        group.messages.push(membership_notice(
            &architect,
            GroupMembershipEvent::Joined {
                description: "designs".into(),
            },
        ));

        let (rows, _) = super::super::folded_transcript_rows(&group, &HashSet::new());
        let shown = rows
            .iter()
            .filter(|row| matches!(row, TranscriptRowKind::Message(_)))
            .count();
        assert_eq!(
            shown, 4,
            "prompt, reply, left notice, and joined notice all stay visible"
        );
    }

    #[test]
    fn sync_member_from_agent_updates_settings_and_protects_unsupported_providers() {
        let mut member = GroupMember {
            session_id: Uuid::new_v4(),
            agent: SubagentDefinition {
                name: "reviewer".into(),
                description: "Old desc".into(),
                provider: Some(ProviderKind::Claude),
                model: Some("claude-sonnet".into()),
                reasoning_effort: Some("medium".into()),
                read_only: true,
                instructions: "Be strict".into(),
                enabled: true,
                builtin: false,
            },
            writer: false,
            removed: false,
            instructions_updated: false,
        };

        // Model, effort, read_only, and description change without touching
        // instructions -> instructions_updated stays false.
        let mut edited = member.agent.clone();
        edited.model = Some("claude-opus".into());
        edited.reasoning_effort = Some("high".into());
        edited.read_only = false;
        edited.description = "New desc".into();
        assert!(sync_member_from_agent(&mut member, &edited, false));
        assert_eq!(member.agent.model.as_deref(), Some("claude-opus"));
        assert_eq!(member.agent.reasoning_effort.as_deref(), Some("high"));
        assert!(member.writer);
        assert!(!member.instructions_updated);
        assert!(!sync_member_from_agent(&mut member, &edited, false));

        // Switching to a member-capable provider and changing instructions
        // updates provider/model and flags instructions_updated.
        edited.provider = Some(ProviderKind::Codex);
        edited.model = Some("gpt-5".into());
        edited.instructions = "Focus on performance".into();
        assert!(sync_member_from_agent(&mut member, &edited, false));
        assert_eq!(member.agent.provider, Some(ProviderKind::Codex));
        assert_eq!(member.agent.model.as_deref(), Some("gpt-5"));
        assert!(member.instructions_updated);

        // Switching to Antigravity updates provider/model and applies rename
        // when allowed, since Antigravity supports child and read-only launches.
        edited.provider = Some(ProviderKind::Antigravity);
        edited.model = Some("gemini-4-neon".into());
        edited.name = "perf-reviewer".into();
        assert!(sync_member_from_agent(&mut member, &edited, true));
        assert_eq!(member.agent.name, "perf-reviewer");
        assert_eq!(member.agent.provider, Some(ProviderKind::Antigravity));
        assert_eq!(member.agent.model.as_deref(), Some("gemini-4-neon"));
    }

    #[test]
    fn group_round_notification_body_skips_interrupted_rounds() {
        let normal = round(GroupReplyOrder::InTurn, &[]);
        assert_eq!(
            group_round_notification_body(TurnStatus::Completed, &normal),
            Some(tr!("session.turn_completed"))
        );
        assert_eq!(
            group_round_notification_body(TurnStatus::Failed, &normal),
            Some(tr!("session.stopped"))
        );
        assert_eq!(
            group_round_notification_body(TurnStatus::Interrupted, &normal),
            None
        );
        assert_eq!(
            group_round_notification_body(TurnStatus::Running, &normal),
            None
        );

        let mut stopped = round(GroupReplyOrder::InTurn, &[]);
        stopped.stopped = true;
        assert_eq!(
            group_round_notification_body(TurnStatus::Completed, &stopped),
            None
        );

        // Retrying a failed member when another member already replied keeps
        // aggregate turn status as Completed, so the retried member's own
        // outcome must govern the notification.
        let mut retry_failed = round(GroupReplyOrder::InTurn, &[]);
        retry_failed.retry = Some(MemberRetry {
            resend: None,
            outcome: Some(false),
        });
        assert_eq!(
            group_round_notification_body(TurnStatus::Completed, &retry_failed),
            Some(tr!("session.stopped"))
        );

        let mut retry_succeeded = round(GroupReplyOrder::InTurn, &[]);
        retry_succeeded.retry = Some(MemberRetry {
            resend: None,
            outcome: Some(true),
        });
        assert_eq!(
            group_round_notification_body(TurnStatus::Completed, &retry_succeeded),
            Some(tr!("session.turn_completed"))
        );

        let mut retry_removed = round(GroupReplyOrder::InTurn, &[]);
        retry_removed.retry = Some(MemberRetry {
            resend: None,
            outcome: None,
        });
        assert_eq!(
            group_round_notification_body(TurnStatus::Completed, &retry_removed),
            None
        );

        let mut retry_stopped = round(GroupReplyOrder::InTurn, &[]);
        retry_stopped.stopped = true;
        retry_stopped.retry = Some(MemberRetry {
            resend: None,
            outcome: Some(false),
        });
        assert_eq!(
            group_round_notification_body(TurnStatus::Completed, &retry_stopped),
            None
        );
    }
}
