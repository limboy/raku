//! Subagents: child sessions a task's agent delegates work to.
//!
//! A provider's `subagent` tool call arrives as
//! `DriverEvent::SubagentRequested` and blocks until it is answered. The app
//! carries the call out the way it runs any session: it creates a hidden
//! child `AgentSession`, submits the delegated prompt, and when the child's
//! turn settles answers the call with the child's final message. See
//! [docs/subagents.md](../../docs/subagents.md).

use super::*;
use crate::model::{
    SubagentCall, SubagentDefinition, SubagentLaunch, SubagentOrigin, SubagentOutcome,
    SubagentRequest, SubagentToolAgent, subagent_result,
};

/// Live subagents one task may have at once. A further call is rejected with
/// a result the delegating model can act on.
const MAX_LIVE_SUBAGENTS: usize = 4;

/// Antigravity enforces a hard 3-minute total deadline on MCP tool calls,
/// unaffected by progress notifications or `mcpServers` config. Promoting a
/// foreground subagent to the background before that cutoff lets long
/// subagents finish and deliver their report instead of failing the call.
const AGY_SUBAGENT_FOREGROUND_LIMIT: Duration = Duration::from_secs(165);

fn foreground_subagent_limit(provider: ProviderKind) -> Option<Duration> {
    match provider {
        ProviderKind::Antigravity => Some(AGY_SUBAGENT_FOREGROUND_LIMIT),
        ProviderKind::Claude | ProviderKind::Codex | ProviderKind::Pi => None,
    }
}

/// Whose model asked for a subagent, and what the child takes from it: a
/// turn of a task, or a scheduled run, which works beside its task's turns.
struct Delegator {
    /// Whom the calls come from and are answered to: the task's session, or
    /// the scheduled run.
    caller: Uuid,
    /// The session the children belong to.
    task: Uuid,
    /// Set when the caller is a scheduled run.
    run: Option<Uuid>,
    turn: Option<Uuid>,
    provider: ProviderKind,
    model: Option<String>,
    reasoning_effort: Option<String>,
    mode: RuntimeMode,
}

impl Delegator {
    /// Whether `session` is a subagent this caller may continue. A task's
    /// turns and its scheduled runs know nothing of each other's subagents.
    fn owns(&self, session: &AgentSession) -> bool {
        session.subagent.as_ref().is_some_and(|origin| {
            origin.parent_session_id == self.task && origin.scheduled_run == self.run
        })
    }
}

/// What a new subagent is asked to do, and who is waiting on it.
struct NewSubagent<'a> {
    parent_turn: Option<Uuid>,
    description: &'a str,
    /// The parent's tool call id, linking the child to its transcript row.
    call_id: Option<String>,
    prompt: String,
    /// The blocked call to answer when the child settles; `None` launches it
    /// in the background.
    request_id: Option<String>,
    runtime_id: Option<Uuid>,
}

/// What a `subagent` tool row says about its child beside its name.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum SubagentRowStatus {
    Working {
        action: String,
        seconds: u64,
    },
    /// How long the run took, when known.
    Settled(Option<u64>),
}

/// How long the last turn of `child` has run by `now`, or took.
fn last_turn_seconds(child: &AgentSession, now: u64) -> Option<u64> {
    let turn = child.turns.last()?;
    let end = match turn.status {
        TurnStatus::Running => now,
        _ => turn.completed_at?,
    };
    Some(end.saturating_sub(turn.started_at))
}

fn subagent_row_status(
    child: &AgentSession,
    call_id: &str,
    working: bool,
    needs_approval: bool,
    now: u64,
) -> SubagentRowStatus {
    if !working {
        return SubagentRowStatus::Settled(
            child
                .subagent
                .as_ref()
                .and_then(|origin| origin.worked_seconds_for(call_id)),
        );
    }
    let action = if needs_approval {
        tr!("group.status_needs_approval")
    } else {
        components::live_activity_name(child).unwrap_or_else(|| tr!("activity.status_running"))
    };
    SubagentRowStatus::Working {
        action,
        seconds: last_turn_seconds(child, now).unwrap_or(0),
    }
}

/// A message the user sent to a child that was still starting. It is queued
/// until `turn`, and only that one, can take it.
#[derive(Clone, Copy)]
struct EarlyMessage {
    child: Uuid,
    turn: Uuid,
    message: Uuid,
}

/// What becomes of an [`EarlyMessage`].
#[derive(Debug, Eq, PartialEq)]
enum EarlyMessageStep {
    Wait,
    Steer,
    /// An ordinary follow-up from here on, or no longer queued at all.
    LeaveQueued,
}

fn early_message_step(
    child: &AgentSession,
    early: EarlyMessage,
    can_steer: bool,
) -> EarlyMessageStep {
    let queued = child
        .queued_messages
        .iter()
        .any(|queued| queued.id == early.message);
    if !queued || child.active_turn_id() != Some(early.turn) {
        EarlyMessageStep::LeaveQueued
    } else if can_steer {
        EarlyMessageStep::Steer
    } else if super::runtime::session_has_active_provider_turn(child) {
        EarlyMessageStep::LeaveQueued
    } else {
        EarlyMessageStep::Wait
    }
}

/// What [`Raku::settled_subagent_report`] found.
enum SettledReport {
    Ready(SubagentOutcome, String),
    /// On its way to a file; reconciling runs again when it is there.
    Storing,
    /// The child was deleted.
    Gone,
}

/// A subagent still working for its task.
struct PendingSubagentCall {
    parent: Uuid,
    /// A tool delegation belongs to one turn, even after promotion. Direct
    /// slash commands are independent of any turn running at launch.
    parent_turn: Option<Uuid>,
    /// The scheduled run of `parent` that delegated, instead of a turn.
    run: Option<Uuid>,
    runtime_id: Option<Uuid>,
    /// The tool call the parent's model is blocked on. `None` once nothing
    /// is: a background launch, `/agent`, or a call promoted by a steer. Its
    /// result is then delivered to the parent as a message.
    request_id: Option<String>,
    /// The tool calls this run answers: the one that started it, and any that
    /// steered it since. Their rows in the task show it at work; the rows of
    /// the child's earlier runs do not.
    call_ids: Vec<String>,
    /// The child settled with a report too long to hand over whole. The call
    /// stays pending, and its turn open, until the report is in a file.
    long_report: Option<LongReport>,
    /// What the task's model steered into the run, each standing for one
    /// message. Any other message that joined it came from the user.
    asked: Vec<String>,
    /// The report of a run that finished before the child took up one of
    /// `asked`, and what the user told the child during it. Both go over
    /// together with the answer to that.
    earlier_report: Option<String>,
    earlier_user_messages: Vec<String>,
}

/// A long report on its way to a file, or what to hand over once it is there.
struct LongReport {
    /// The child's turn that wrote it; a later turn makes it stale.
    turn: Uuid,
    outcome: SubagentOutcome,
    /// `None` while the file is being written.
    handover: Option<String>,
}

/// What [`PendingSubagentCall::settle`] decided.
#[derive(Debug, Eq, PartialEq)]
enum SettledStep {
    Ready(SubagentOutcome, String),
    /// The caller puts this report in a file; asked again meanwhile, the call
    /// answers [`SettledStep::Storing`].
    Store {
        turn: Uuid,
        turn_count: usize,
        report: String,
    },
    Storing,
}

/// What a pass of [`Raku::reconcile_subagents`] does with a child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChildStep {
    Wait,
    /// Nothing is waiting for its report any more.
    Stop,
    Settle,
}

/// `preparing` is a child whose provider is still starting; `late_request`
/// one that finished before it could take up a request of its task's model.
fn child_step(abandoned: bool, preparing: bool, busy: bool, late_request: bool) -> ChildStep {
    match (abandoned, preparing) {
        // A start cannot be interrupted. The call stays pending, so that the
        // child is stopped as soon as its start is over.
        (true, true) => ChildStep::Wait,
        (true, false) => ChildStep::Stop,
        // A blocking call waits while both run; a background child only needs
        // to finish, whatever its task is doing. The provider's answer about
        // a late request wakes the event pump.
        (false, _) if preparing || busy || late_request => ChildStep::Wait,
        (false, _) => ChildStep::Settle,
    }
}

/// What the delegating model gets for a long report. One that could not be
/// put in a file goes over whole: a long report beats a lost one.
fn handed_over_report(
    report: String,
    stored: anyhow::Result<raku_client::WorkspaceResult>,
) -> String {
    match stored {
        Ok(raku_client::WorkspaceResult::SubagentReportStored { path }) => {
            crate::model::subagent_report_excerpt(&report, &path)
        }
        Ok(_) => report,
        Err(error) => {
            eprintln!("could not store a subagent report: {error:#}");
            report
        }
    }
}

impl PendingSubagentCall {
    /// Whom the call came from, which is where its answer goes.
    fn caller(&self) -> Uuid {
        self.run.unwrap_or(self.parent)
    }

    /// Whether nothing will read the report of this call, given whether its
    /// caller is still at work. A task reads a background report later, but a
    /// scheduled run is gone for good once it ends.
    fn is_abandoned(&self, caller_at_work: bool) -> bool {
        !caller_at_work && (self.request_id.is_some() || self.run.is_some())
    }

    /// The next step for the report of `child`, which finished its turn. Every
    /// pass of the event pump asks while a report is being stored, so that
    /// answer comes before the report is copied.
    fn settle(&mut self, child: &AgentSession) -> SettledStep {
        let turn = child.turns.last();
        if let Some(long) = &self.long_report
            && turn.is_some_and(|turn| turn.id == long.turn)
        {
            return match &long.handover {
                Some(report) => {
                    SettledStep::Ready(long.outcome, self.with_user_messages(child, report))
                }
                None => SettledStep::Storing,
            };
        }
        let (outcome, report) = subagent_report(child);
        let report = self.with_earlier_report(report);
        let Some(turn) = turn.filter(|_| crate::model::subagent_report_is_long(&report)) else {
            return SettledStep::Ready(outcome, self.with_user_messages(child, &report));
        };
        self.long_report = Some(LongReport {
            turn: turn.id,
            outcome,
            handover: None,
        });
        SettledStep::Store {
            turn: turn.id,
            turn_count: turn.turn_count,
            report,
        }
    }

    /// Keep what to hand over for `turn`. Returns whether the call was
    /// waiting for it.
    fn report_stored(&mut self, turn: Uuid, report: String) -> bool {
        let Some(long) = self
            .long_report
            .as_mut()
            .filter(|long| long.turn == turn && long.handover.is_none())
        else {
            return false;
        };
        long.handover = Some(report);
        true
    }

    /// What the user told the child during its last run, as quotes, and which
    /// of `asked` did not join that run. The same text can come from both, so
    /// each request accounts for one message only.
    fn split_last_run(&self, child: &AgentSession) -> (Vec<String>, Vec<String>) {
        let mut open = self.asked.clone();
        let turn = child.turns.last().map(|turn| turn.id);
        let quotes = child
            .messages
            .iter()
            .filter(|message| {
                turn.is_some() && message.turn_id == turn && message.role == MessageRole::User
            })
            // The first one started the run.
            .skip(1)
            .filter(|message| {
                let request = open
                    .iter()
                    .position(|asked| same_message(asked, &message.content));
                if let Some(index) = request {
                    open.remove(index);
                }
                request.is_none()
            })
            .map(|message| quoted_user_message(message.visible_content()))
            .collect();
        (quotes, open)
    }

    /// `report`, after what the user told the child. The model would
    /// otherwise take a change of course for a mistake.
    fn with_user_messages(&self, child: &AgentSession, report: &str) -> String {
        let mut quotes = self.earlier_user_messages.clone();
        quotes.extend(self.split_last_run(child).0);
        if quotes.is_empty() {
            return report.to_owned();
        }
        format!(
            "While the subagent worked, the user told it:\n\n{}\n\nIts report:\n\n{report}",
            quotes.join("\n\n")
        )
    }

    /// `report` after the reports of the runs before it.
    fn with_earlier_report(&self, report: String) -> String {
        match &self.earlier_report {
            Some(earlier) => format!("{earlier}\n\n{report}"),
            None => report,
        }
    }

    /// Whether `child` finished its turn before the provider said what became
    /// of a request from the task's model. If it came too late, the child
    /// still has to answer it, so the report waits. `steers` are the child's
    /// steers without an outcome.
    fn awaits_late_request(
        &self,
        child: &AgentSession,
        steers: &VecDeque<ComposerSubmission>,
    ) -> bool {
        if self.asked.is_empty() || steers.is_empty() || !finished_cleanly(child) {
            return false;
        }
        let (_, open) = self.split_last_run(child);
        steers
            .iter()
            .any(|steer| open.iter().any(|asked| same_message(asked, &steer.prompt)))
    }

    /// Let a settled child go on when the task's model asked it for more and
    /// that arrived too late to join the run. Keeps the finished run's report
    /// and puts the request at the front of the queue. Returns whether there
    /// was one.
    fn take_up_queued_request(&mut self, child: &mut AgentSession) -> bool {
        let (quotes, mut open) = self.split_last_run(child);
        let Some((request, queued)) = open.iter().enumerate().find_map(|(index, asked)| {
            let queued = child
                .queued_messages
                .iter()
                .position(|message| same_message(asked, &message.content))?;
            Some((index, queued))
        }) else {
            return false;
        };
        open.remove(request);
        self.asked = open;
        self.earlier_user_messages.extend(quotes);
        self.earlier_report = Some(self.with_earlier_report(subagent_report(child).1));
        self.long_report = None;
        let request = child.queued_messages.remove(queued);
        child.queued_messages.insert(0, request);
        true
    }

    fn is_storing(&self) -> bool {
        self.long_report
            .as_ref()
            .is_some_and(|long| long.handover.is_none())
    }

    fn holds_turn(&self, session: &AgentSession) -> bool {
        self.parent == session.id
            && self.parent_turn.is_some()
            && self.parent_turn == session.active_turn_id()
            && self.request_id.is_none()
    }
}

/// The provider may finish before a delegated report arrives, or vice
/// versa. Keep reports off the user's follow-up queue in both cases.
#[derive(Default)]
pub(super) struct SubagentHandoff {
    /// Unlike a provider-native park, the driver is idle and needs a prompt.
    pub(super) parked: bool,
    /// Reports of the turn's own delegations, waiting for the continuation.
    pub(super) reports: Vec<ComposerSubmission>,
    /// Prompts of delegated report steers still in flight. A rejected or
    /// withdrawn one is retried as the continuation; an `/agent` report is
    /// independent of the turn and goes back to the follow-up queue.
    pub(super) delegated_steers: HashSet<String>,
    /// A continuation prompt was sent; the provider has not started it yet.
    /// Only a started continuation counts as a native turn.
    pub(super) continuation_pending: bool,
}

/// Why [`SubagentHandoff::resume`] sent nothing, with the input it was given
/// so the caller can still deliver it.
type UnsentInput = Option<(ComposerSubmission, String)>;

impl SubagentHandoff {
    /// Called only at a provider finish. The app's turn can settle once
    /// there are neither outstanding calls nor undelivered reports.
    pub(super) fn park_on_finish(&mut self, success: bool, outstanding: bool) -> bool {
        self.parked = success && (outstanding || !self.reports.is_empty());
        self.parked
    }

    /// Combine parallel reports into one provider prompt. Each report still
    /// has its own ordered notice and link in the original turn. A user steer
    /// can wake the idle model early, before all the reports are in.
    fn resume(
        &mut self,
        session: &mut AgentSession,
        input: Option<(ComposerSubmission, String)>,
    ) -> Result<String, UnsentInput> {
        let resumable = self.parked
            && (!self.reports.is_empty() || input.is_some())
            && session.status == SessionStatus::Background
            && session
                .turns
                .last()
                .is_some_and(|turn| turn.status == TurnStatus::Running);
        if !resumable {
            return Err(input);
        }
        self.parked = false;
        self.continuation_pending = true;
        session.status = SessionStatus::Working;
        session.updated_at = unix_time();
        let mut prompt = String::new();
        for report in self.reports.drain(..) {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&report.prompt);
            session.push_user_message_with_presentation(
                report.prompt,
                report.display_content,
                vec![],
            );
        }
        if let Some((submission, provider_prompt)) = input {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&provider_prompt);
            session.push_user_message_with_tokens(
                submission.prompt,
                submission.display_content,
                submission.attachments,
                submission.tokens,
            );
        }
        Ok(prompt)
    }

    /// The provider started a turn. If it is the continuation sent by
    /// [`Self::resume`], it now counts as a native turn of the running one,
    /// which rewind and fork must account for.
    pub(super) fn confirm_continuation(&mut self, session: &mut AgentSession) -> bool {
        if !std::mem::take(&mut self.continuation_pending) {
            return false;
        }
        let Some(turn) = session
            .turns
            .last_mut()
            .filter(|turn| turn.status == TurnStatus::Running)
        else {
            return false;
        };
        turn.provider_continuations += 1;
        true
    }
}

impl ComposerSubmission {
    pub(super) fn is_subagent_report(&self) -> bool {
        self.display_content.is_some()
            && self.prompt.starts_with("<subagent")
            && crate::model::parse_subagent_result(&self.prompt).is_some()
    }
}

impl SessionRuntime {
    /// Whether a report of this turn's own delegations is still being
    /// steered in. `/agent` reports do not hold the turn.
    pub(super) fn has_pending_report_steer(&self) -> bool {
        self.pending_steers.iter().any(|submission| {
            self.subagent_handoff
                .delegated_steers
                .contains(&submission.prompt)
        })
    }

    /// Wake a parked turn with its reports and any user input. Returns the
    /// input unsent when the turn could not be resumed, so the caller can
    /// queue it instead of losing it.
    pub(super) fn resume_subagent_wait(
        &mut self,
        session: &mut AgentSession,
        input: Option<(ComposerSubmission, String)>,
    ) -> Option<ComposerSubmission> {
        match self.subagent_handoff.resume(session, input) {
            Ok(prompt) => {
                self.last_active_at = Instant::now();
                self.expect_provider_response();
                self.driver.prompt(prompt);
                None
            }
            Err(input) => input.map(|(submission, _)| submission),
        }
    }
}

#[derive(Debug, Default)]
struct SubagentIndex {
    /// Parent task → its subagents, oldest first.
    by_parent: HashMap<Uuid, Vec<Uuid>>,
    /// (parent task, tool call id) → the subagent that call launched or
    /// continued.
    by_call: HashMap<(Uuid, String), Uuid>,
    /// Every subagent session, for the per-frame "is this tab a subagent".
    children: HashSet<Uuid>,
}

const MAX_RECENT_SUBAGENT_ANSWERS: usize = 128;

/// Everything the desktop keeps for subagents beyond their sessions.
pub(super) struct SubagentsState {
    /// Calls waiting on a child, keyed by that child's session.
    pending: HashMap<Uuid, PendingSubagentCall>,
    /// Calls seen while draining driver or owner channels, started once every
    /// runtime has been put back.
    requests: Vec<(Uuid, Option<Uuid>, SubagentRequest)>,
    /// Steered in once their turn runs.
    early_messages: Vec<EarlyMessage>,
    /// Bounded recent `(parent, runtime_id, request_id) -> result` answers for
    /// idempotent owner-channel reconnect delivery.
    recent_answers: VecDeque<((Uuid, Option<Uuid>, String), String)>,
    /// Parent and call lookups, rebuilt only when subagents change.
    index: RefCell<Option<Rc<SubagentIndex>>>,
    /// Settling a call can stop a session, which settles calls in turn.
    reconciling: bool,
    pub(super) settings: settings_page::SubagentSettingsState,
}

impl SubagentsState {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            pending: HashMap::new(),
            requests: Vec::new(),
            early_messages: Vec::new(),
            recent_answers: VecDeque::new(),
            index: RefCell::new(None),
            reconciling: false,
            settings: settings_page::SubagentSettingsState::new(cx),
        }
    }

    /// Queues a `subagent` request while deduplicating against queued, running,
    /// and recently answered `(parent, runtime_id, request_id)` tuples.
    pub(super) fn queue_owner_request(
        &mut self,
        parent: Uuid,
        runtime_id: Option<Uuid>,
        request: SubagentRequest,
    ) -> Option<String> {
        if let Some((_, cached)) =
            self.recent_answers.iter().rev().find(|(key, _)| {
                key.0 == parent && key.1 == runtime_id && key.2 == request.request_id
            })
        {
            return Some(cached.clone());
        }
        if self.requests.iter().any(|(p, r, existing)| {
            *p == parent && *r == runtime_id && existing.request_id == request.request_id
        }) {
            return None;
        }
        if self.pending.values().any(|call| {
            call.caller() == parent
                && call.runtime_id == runtime_id
                && call.request_id.as_deref() == Some(request.request_id.as_str())
        }) {
            return None;
        }
        self.requests.push((parent, runtime_id, request));
        None
    }

    fn record_answer(
        &mut self,
        parent: Uuid,
        runtime_id: Option<Uuid>,
        request_id: String,
        result: String,
    ) {
        if self.recent_answers.len() >= MAX_RECENT_SUBAGENT_ANSWERS {
            self.recent_answers.pop_front();
        }
        self.recent_answers
            .push_back(((parent, runtime_id, request_id), result));
    }

    /// Whether `child` works for a scheduled run, so that nobody is there to
    /// approve what it asks for.
    pub(super) fn is_unattended(&self, child: Uuid) -> bool {
        self.pending
            .get(&child)
            .is_some_and(|call| call.run.is_some())
    }

    /// Whether a drain has anything to start or settle.
    pub(super) fn has_work(&self) -> bool {
        !self.requests.is_empty() || !self.pending.is_empty()
    }
}

/// The access mode a subagent launches with, and whether it runs under the
/// read-only execution policy.
///
/// A child never gets wider access than its task. When the agent's provider
/// cannot run under the task's access mode, the child is launched read-only
/// rather than in whatever mode that provider supports: Pi supports only Full
/// access, so falling back to its "narrowest" mode would widen a Supervised
/// task's subagent to Full access.
pub(super) fn subagent_access(
    agent_read_only: bool,
    provider: ProviderKind,
    parent_mode: RuntimeMode,
) -> (RuntimeMode, bool) {
    if !agent_read_only && provider.validate_access_mode(parent_mode).is_ok() {
        (parent_mode, false)
    } else {
        (side_chat::side_chat_runtime_mode(provider), true)
    }
}

/// The agent an agent-mention link names, if `target` is such a link.
pub(super) fn agent_link_name(target: &str) -> Option<&str> {
    let name = target.strip_prefix(md::render::AGENT_LINK_PREFIX)?;
    SubagentDefinition::is_valid_name(name).then_some(name)
}

fn build_subagent_index(sessions: &[AgentSession]) -> SubagentIndex {
    let mut children = sessions
        .iter()
        .filter_map(|session| Some((session, session.subagent.as_ref()?)))
        .collect::<Vec<_>>();
    children.sort_by_key(|(session, _)| session.created_at);
    let mut index = SubagentIndex::default();
    for (session, origin) in children {
        index.children.insert(session.id);
        index
            .by_parent
            .entry(origin.parent_session_id)
            .or_default()
            .push(session.id);
        for call_id in origin.call_ids() {
            index
                .by_call
                .insert((origin.parent_session_id, call_id.to_owned()), session.id);
        }
    }
    index
}

/// The prompt a fresh subagent receives: a line saying what it is, the
/// agent's own instructions, then the delegated task. The transcript shows
/// only the task.
fn subagent_prompt(instructions: &str, task: &str) -> String {
    let instructions = instructions.trim();
    let mut prompt = String::from(crate::model::SUBAGENT_PROMPT_PREFIX);
    if !instructions.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(instructions);
    }
    prompt.push('\n');
    prompt.push_str(crate::model::SUBAGENT_TASK_MARKER);
    prompt.push_str(task);
    prompt
}

/// The answer for a child that is gone.
fn deleted_result() -> String {
    subagent_result(
        None,
        SubagentOutcome::Cancelled,
        "The subagent was deleted before it finished.",
    )
}

/// Splits `/name task` into the name and a non-empty task.
fn parse_agent_command(prompt: &str) -> Option<(&str, &str)> {
    let rest = prompt.trim().strip_prefix('/')?;
    let (name, task) = rest.split_once(char::is_whitespace)?;
    let task = task.trim();
    (SubagentDefinition::is_valid_name(name) && !task.is_empty()).then_some((name, task))
}

/// Everything a stopped child wrote in `turn`. No message of it is the
/// answer yet, so none is preferred: findings may sit in any of them.
fn written_so_far(session: &AgentSession, turn: Uuid) -> String {
    // What Raku itself puts in a stopped turn that has no reply.
    let placeholder = tr!("session.stopped");
    session
        .messages
        .iter()
        .filter(|message| {
            message.turn_id == Some(turn)
                && message.role == MessageRole::Assistant
                && message.error.is_none()
        })
        .map(|message| message.visible_content().trim())
        .filter(|text| !text.is_empty() && *text != placeholder)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The queue and the transcript may trim a message on the way.
fn same_message(one: &str, other: &str) -> bool {
    one.trim() == other.trim()
}

/// Whether `child` is idle after a turn that ended well. Only then do queued
/// messages run on their own.
fn finished_cleanly(child: &AgentSession) -> bool {
    !child.is_busy()
        && child
            .turns
            .last()
            .is_some_and(|turn| turn.status == TurnStatus::Completed)
}

/// Whether a steer the provider gave back runs next by itself. A task's stays
/// with the user. Nobody may be watching a subagent's queue, and its own task
/// may be waiting for the answer.
pub(super) fn withdrawn_steer_runs_next(session: &AgentSession) -> bool {
    session.is_subagent() && finished_cleanly(session)
}

/// A message as a Markdown quote. A long one is cut: the report matters more.
fn quoted_user_message(text: &str) -> String {
    const MAX_CHARS: usize = 500;
    let text = text.trim();
    let end = text.char_indices().nth(MAX_CHARS).map(|(end, _)| end);
    let mut quote = text[..end.unwrap_or(text.len())]
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    if end.is_some() {
        quote.push('…');
    }
    quote
}

/// How a settled child's last turn ended, and the text to report for it.
fn subagent_report(session: &AgentSession) -> (SubagentOutcome, String) {
    let Some(turn) = session.turns.last() else {
        return (
            SubagentOutcome::Failed,
            "The subagent could not be started.".to_owned(),
        );
    };
    // A steer joins the turn as a user message. When nothing was written after
    // it, the reply before it is still the answer.
    let last_reply = session.messages.iter().rev().find(|message| {
        message.turn_id == Some(turn.id)
            && message.role == MessageRole::Assistant
            && !message.visible_content().trim().is_empty()
    });
    match turn.status {
        TurnStatus::Completed => match last_reply.filter(|message| message.error.is_none()) {
            Some(message) => (
                SubagentOutcome::Completed,
                message.visible_content().to_owned(),
            ),
            None => (
                SubagentOutcome::Failed,
                "The subagent finished without a report.".to_owned(),
            ),
        },
        TurnStatus::Interrupted | TurnStatus::Running => {
            let written = written_so_far(session, turn.id);
            let report = if written.is_empty() {
                "The subagent was stopped before it finished.".to_owned()
            } else {
                format!(
                    "The subagent was stopped before it finished, so this is incomplete. \
                     What it had written:\n\n{written}"
                )
            };
            (SubagentOutcome::Cancelled, report)
        }
        TurnStatus::Failed => {
            let mut report = last_reply
                .map(|message| message.visible_content().to_owned())
                .unwrap_or_else(|| "The subagent failed.".to_owned());
            if let Some(detail) = last_reply
                .and_then(|message| message.error.as_ref())
                .and_then(|error| error.detail.as_deref())
            {
                report.push('\n');
                report.push_str(detail);
            }
            (SubagentOutcome::Failed, report)
        }
    }
}

impl Raku {
    pub(super) fn invalidate_subagent_index(&self) {
        self.subagents.index.borrow_mut().take();
    }

    fn subagent_index(&self) -> Rc<SubagentIndex> {
        self.subagents
            .index
            .borrow_mut()
            .get_or_insert_with(|| Rc::new(build_subagent_index(&self.state.sessions)))
            .clone()
    }

    pub(super) fn live_subagent_parents(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.subagents.pending.values().map(|call| call.parent)
    }

    /// Subagents `parent` delegated to, oldest first.
    pub(super) fn subagent_ids_for(&self, parent: Uuid) -> Vec<Uuid> {
        self.subagent_index()
            .by_parent
            .get(&parent)
            .cloned()
            .unwrap_or_default()
    }

    /// The subagent a `subagent` tool row launched, once it exists.
    pub(super) fn subagent_for_call(&self, parent: Uuid, call_id: &str) -> Option<Uuid> {
        self.subagent_index()
            .by_call
            .get(&(parent, call_id.to_owned()))
            .copied()
    }

    /// Subagents of `parent` still working. Reads only the pending-call map,
    /// so the header badge can ask on every frame.
    pub(super) fn live_subagent_count(&self, parent: Uuid) -> usize {
        self.subagents
            .pending
            .values()
            .filter(|call| call.parent == parent)
            .count()
    }

    /// The newest subagents of `parent`, newest first, each with its state
    /// in the background-work vocabulary. The work menu renders this on
    /// every frame it is open: one pass over the sessions, no lookups.
    pub(super) fn subagent_work_statuses(
        &self,
        parent: Uuid,
        limit: usize,
    ) -> Vec<(&AgentSession, BackgroundWorkStatus)> {
        let mut children = self
            .state
            .sessions
            .iter()
            .filter(|session| {
                session
                    .subagent
                    .as_ref()
                    .is_some_and(|origin| origin.parent_session_id == parent)
            })
            .collect::<Vec<_>>();
        children.sort_by_key(|session| std::cmp::Reverse(session.created_at));
        children.truncate(limit);
        children
            .into_iter()
            .map(|session| {
                let status = if self.submission_preparations.contains(&session.id) {
                    BackgroundWorkStatus::Starting
                } else if session.is_busy() {
                    BackgroundWorkStatus::Running
                } else {
                    match session.turns.last().map(|turn| turn.status) {
                        Some(TurnStatus::Completed) => BackgroundWorkStatus::Completed,
                        Some(TurnStatus::Interrupted) => BackgroundWorkStatus::Stopped,
                        Some(TurnStatus::Running) => BackgroundWorkStatus::Lost,
                        // A skeleton has not loaded its turns; it ran before.
                        None if !session.detail_loaded => BackgroundWorkStatus::Completed,
                        Some(TurnStatus::Failed) | None => BackgroundWorkStatus::Failed,
                    }
                };
                (session, status)
            })
            .collect()
    }

    /// A runtime learns its agents when it starts — Pi's extension and Claude
    /// Code's tool list at launch, a resumed Codex thread from its first
    /// prompt's note. After an agent edit, release every idle task runtime,
    /// by the same rule the idle sweep uses, so the next prompt starts one
    /// with the current list. Busy tasks keep theirs until they are idle.
    pub(super) fn release_runtimes_for_agent_change(&mut self) {
        let stale = self
            .runtimes
            .keys()
            .copied()
            .filter(|session_id| {
                let session = self
                    .state
                    .sessions
                    .iter()
                    .find(|session| session.id == *session_id);
                session.is_some_and(|session| !session.is_child())
                    && !self.submission_preparations.contains(session_id)
                    && !self.goal_runtime_starts.contains(session_id)
                    && self.live_subagent_count(*session_id) == 0
                    && session_is_reapable(
                        session,
                        Duration::MAX,
                        self.session_has_live_background_work(*session_id),
                    )
            })
            .collect::<Vec<_>>();
        for session_id in stale {
            if let Some(runtime) = self.runtimes.remove(&session_id) {
                if let Some(rt_id) = runtime.runtime_id {
                    self.cancel_host_tools_for_runtime(
                        session_id,
                        rt_id,
                        host_tools::CancelDisposition::SuppressReply,
                    );
                }
                runtime.driver.close();
            }
        }
    }

    /// Whether `child` is still working for its task. One map lookup, safe
    /// on a frame.
    /// Whether `child` is working for this tool call, not a later one.
    pub(super) fn subagent_call_is_working(&self, child: Uuid, call_id: &str) -> bool {
        self.subagents
            .pending
            .get(&child)
            .is_some_and(|call| call.call_ids.iter().any(|id| id == call_id))
    }

    /// Read on every frame a tool row is visible, from sessions already in
    /// memory. A working child already repaints the transcript: its events at
    /// the stream cadence, its elapsed time once a second.
    pub(super) fn subagent_row_status(
        &self,
        child: Uuid,
        call_id: &str,
    ) -> Option<SubagentRowStatus> {
        let session = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == child)?;
        Some(subagent_row_status(
            session,
            call_id,
            self.subagent_call_is_working(child, call_id),
            self.awaits_approval(child),
            unix_time(),
        ))
    }

    pub(super) fn is_subagent_session(&self, id: Uuid) -> bool {
        self.subagent_index().children.contains(&id)
    }

    /// A deleted session takes its place in any delegation with it.
    pub(super) fn forget_subagent_session(&mut self, id: Uuid) {
        if let Some(call) = self.subagents.pending.remove(&id)
            && let Some(run) = call.run
        {
            // The run waits for this report, whichever way it was to arrive.
            let result = deleted_result();
            match call.request_id {
                Some(request_id) => {
                    self.answer_subagent_call(run, call.runtime_id, request_id, result);
                }
                None => self.deliver_run_report(run, result),
            }
        }
        self.subagents.pending.retain(|_, call| call.parent != id);
        self.subagents
            .early_messages
            .retain(|early| early.child != id);
        self.subagents
            .requests
            .retain(|(parent, _, _)| *parent != id);
        self.invalidate_subagent_index();
    }

    pub(super) fn provider_is_available(&self, provider: ProviderKind) -> bool {
        provider.capabilities().subagent_target
            && !self.state.disabled_providers.contains(&provider)
            && self
                .provider_probe(provider)
                .is_some_and(|probe| probe.path.is_some())
    }

    /// Whether `agent` can run for a task on `task_provider` right now.
    pub(super) fn subagent_is_available(
        &self,
        agent: &SubagentDefinition,
        task_provider: ProviderKind,
    ) -> bool {
        self.provider_is_available(agent.provider.unwrap_or(task_provider))
    }

    /// The agents a task on `provider` may delegate to, as its model and the
    /// composer's `@` list see them. Every provider carries Raku's `subagent`
    /// tool: Pi through its extension, Claude Code through an in-process MCP
    /// server, Codex as a dynamic tool, Antigravity through a per-runtime
    /// loopback HTTP MCP server.
    pub(super) fn subagent_tool_agents(&self, provider: ProviderKind) -> Vec<SubagentToolAgent> {
        self.state
            .subagents
            .iter()
            .filter(|agent| agent.enabled && self.subagent_is_available(agent, provider))
            .map(|agent| SubagentToolAgent {
                name: agent.name.clone(),
                description: agent.description.clone(),
            })
            .collect()
    }

    /// A session's part in delegation, decided when its runtime starts.
    pub(super) fn subagent_launch_for(&self, session: &AgentSession) -> SubagentLaunch {
        if session.is_subagent() || session.is_group_member() {
            return SubagentLaunch {
                agents: Vec::new(),
                child: true,
                delegates: false,
                group_member: session.is_group_member(),
                scheduled: None,
            };
        }
        if session.is_side_chat() {
            return SubagentLaunch::default();
        }
        let agents = self.subagent_tool_agents(session.provider);
        SubagentLaunch {
            // A task's own agent may delegate even while no agent is enabled:
            // Codex fixes a thread's tools at start, so later-enabled agents
            // only reach it through the tool declared now.
            delegates: true,
            agents,
            child: false,
            group_member: false,
            scheduled: None,
        }
    }

    /// Tie the tool call that continued `child` to it, so the call's row
    /// opens the child and shows this run.
    fn link_resumed_call(&mut self, child: Uuid, call_id: Option<String>) {
        let Some((origin, call_id)) = self
            .state
            .session_mut(child)
            .and_then(|session| session.subagent.as_mut())
            .zip(call_id)
        else {
            return;
        };
        let parent = origin.parent_session_id;
        origin.resumed_calls.push(SubagentCall {
            call_id,
            worked_seconds: None,
        });
        self.invalidate_subagent_index();
        // The tool row gains its link to the child.
        if self.state.selected_session == Some(parent) {
            self.remeasure_transcript_tail();
        }
    }

    fn answer_subagent_call(
        &mut self,
        parent: Uuid,
        runtime_id: Option<Uuid>,
        request_id: String,
        result: String,
    ) {
        self.subagents
            .record_answer(parent, runtime_id, request_id.clone(), result.clone());
        if let Some(rt_id) = runtime_id {
            let _ = self
                .daemon
                .client()
                .respond_subagent(parent, rt_id, request_id, result);
        } else if let Some(runtime) = self.runtimes.get(&parent) {
            runtime.driver.respond_subagent(request_id, result);
        }
    }

    fn reject_subagent_call(
        &mut self,
        parent: Uuid,
        runtime_id: Option<Uuid>,
        request: SubagentRequest,
        reason: String,
    ) {
        self.answer_subagent_call(
            parent,
            runtime_id,
            request.request_id,
            subagent_result(None, SubagentOutcome::Rejected, &reason),
        );
    }

    /// The answer to a call whose subagent keeps working after it returns.
    fn running_result(child: Uuid) -> String {
        subagent_result(
            Some(child),
            SubagentOutcome::Running,
            "The subagent is working in the background. Its report will arrive as a \
             message when it finishes. Do not sleep, poll, or duplicate its work.",
        )
    }

    /// Who `caller` is: a task's session, or a scheduled run in flight.
    fn delegator(&self, caller: Uuid) -> Option<Delegator> {
        if let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == caller)
        {
            return (!session.is_child()).then(|| Delegator {
                caller,
                task: caller,
                run: None,
                turn: session.active_turn_id(),
                provider: session.provider,
                model: session.model.clone(),
                reasoning_effort: session.reasoning_effort.clone(),
                mode: session.runtime_mode,
            });
        }
        let (task, run) = self.acting_run(caller)?;
        Some(Delegator {
            caller,
            task,
            run: Some(caller),
            turn: None,
            provider: run.provider,
            model: run.model.clone(),
            reasoning_effort: run.reasoning_effort.clone(),
            mode: run.mode,
        })
    }

    /// Start a fresh subagent session for `delegator` and submit its task.
    /// The caller has already checked the agent and the live-subagent limit.
    fn launch_subagent(
        &mut self,
        delegator: &Delegator,
        agent: &SubagentDefinition,
        launch: NewSubagent<'_>,
        cx: &mut Context<Self>,
    ) -> Option<Uuid> {
        let NewSubagent {
            parent_turn,
            description,
            call_id,
            prompt,
            request_id: call,
            runtime_id,
        } = launch;
        let parent_id = delegator.task;
        let parent = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == parent_id && !session.is_child())?;
        let parent_provider = delegator.provider;
        let provider = agent.provider.unwrap_or(parent_provider);
        let same_provider = provider == parent_provider;
        let mut session = AgentSession::new(parent.project_id, provider);
        session.workspace = match &parent.workspace {
            // A subagent works where its task works and never creates a
            // worktree of its own.
            SessionWorkspace::NewWorktree { .. } => SessionWorkspace::Local,
            workspace => workspace.clone(),
        };
        session.model = agent
            .model
            .clone()
            .or_else(|| same_provider.then(|| delegator.model.clone()).flatten());
        session.reasoning_effort = agent.reasoning_effort.clone().or_else(|| {
            (same_provider && agent.model.is_none())
                .then(|| delegator.reasoning_effort.clone())
                .flatten()
        });
        let (runtime_mode, read_only) = subagent_access(agent.read_only, provider, delegator.mode);
        session.runtime_mode = runtime_mode;
        let description = if description.is_empty() {
            agent.name.clone()
        } else {
            description.to_owned()
        };
        session.set_title(&description);
        session.subagent = Some(SubagentOrigin {
            parent_session_id: parent_id,
            call_id: call_id.clone(),
            agent: agent.name.clone(),
            description,
            read_only,
            background: call.is_none(),
            delivered: false,
            worked_seconds: None,
            resumed_calls: Vec::new(),
            scheduled_run: delegator.run,
        });
        let child_id = session.id;
        let blocking_request_id = call.clone();
        self.state.push_session(session);
        self.invalidate_subagent_index();
        if let Some(run) = delegator.run
            && call.is_none()
        {
            self.expect_run_report(run);
        }
        self.subagents.pending.insert(
            child_id,
            PendingSubagentCall {
                parent: parent_id,
                parent_turn,
                run: delegator.run,
                runtime_id,
                request_id: call,
                call_ids: call_id.into_iter().collect(),
                long_report: None,
                asked: Vec::new(),
                earlier_report: None,
                earlier_user_messages: Vec::new(),
            },
        );
        if let Some(request_id) = blocking_request_id {
            self.schedule_subagent_promotion(parent_provider, child_id, request_id, cx);
        }
        self.submit_submission_for_session(
            child_id,
            ComposerSubmission {
                prompt: subagent_prompt(&agent.instructions, &prompt),
                display_content: Some(prompt),
                attachments: Vec::new(),
                tokens: Vec::new(),
                reply_to: None,
                route: None,
            },
            cx,
        );
        // The tool row gains its link to the child.
        if self.state.selected_session == Some(parent_id) {
            self.remeasure_transcript_tail();
        }
        cx.notify();
        Some(child_id)
    }

    fn live_subagents_for(&self, caller: Uuid) -> usize {
        self.subagents
            .pending
            .values()
            .filter(|call| call.caller() == caller)
            .count()
    }

    fn too_many_subagents(&self) -> String {
        format!(
            "{MAX_LIVE_SUBAGENTS} subagents are already running for this task. \
             Wait for one to finish before starting another."
        )
    }

    /// Carry out a `subagent` call: start or continue a child, or answer the
    /// call with the reason it cannot run.
    fn start_subagent(
        &mut self,
        parent_id: Uuid,
        runtime_id: Option<Uuid>,
        request: SubagentRequest,
        cx: &mut Context<Self>,
    ) {
        let Some(delegator) = self.delegator(parent_id) else {
            self.reject_subagent_call(
                parent_id,
                runtime_id,
                request,
                "Subagents cannot delegate to other subagents.".to_owned(),
            );
            return;
        };
        if request.prompt.is_empty() {
            self.reject_subagent_call(
                parent_id,
                runtime_id,
                request,
                "The subagent prompt is empty.".to_owned(),
            );
            return;
        }
        if let Some(session_id) = request.session_id.clone() {
            self.continue_subagent(&delegator, runtime_id, &session_id, request, cx);
            return;
        }
        let agents = self.subagent_tool_agents(delegator.provider);
        let Some(agent) = self
            .state
            .subagents
            .iter()
            .find(|agent| {
                agent.name == request.agent && agents.iter().any(|tool| tool.name == agent.name)
            })
            .cloned()
        else {
            let available = agents
                .iter()
                .map(|agent| agent.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            self.reject_subagent_call(
                parent_id,
                runtime_id,
                request.clone(),
                format!(
                    "There is no agent named \"{}\". Available agents: {available}.",
                    request.agent
                ),
            );
            return;
        };
        if self.live_subagents_for(parent_id) >= MAX_LIVE_SUBAGENTS {
            let reason = self.too_many_subagents();
            self.reject_subagent_call(parent_id, runtime_id, request, reason);
            return;
        }
        let background = request.background;
        let request_id = request.request_id.clone();
        let Some(child) = self.launch_subagent(
            &delegator,
            &agent,
            NewSubagent {
                parent_turn: delegator.turn,
                description: &request.description,
                call_id: request.call_id,
                prompt: request.prompt,
                request_id: (!background).then(|| request_id.clone()),
                runtime_id,
            },
            cx,
        ) else {
            return;
        };
        if background {
            self.answer_subagent_call(
                parent_id,
                runtime_id,
                request_id,
                Self::running_result(child),
            );
        }
    }

    /// Send an existing subagent a follow-up. An idle child takes it as a new
    /// turn, tracked like a fresh call; a running background child is
    /// steered, and its pending report covers both.
    fn continue_subagent(
        &mut self,
        delegator: &Delegator,
        runtime_id: Option<Uuid>,
        session_id: &str,
        request: SubagentRequest,
        cx: &mut Context<Self>,
    ) {
        let parent_id = delegator.caller;
        let Some(child) = Uuid::parse_str(session_id.trim()).ok().filter(|id| {
            self.state
                .sessions
                .iter()
                .any(|session| session.id == *id && delegator.owns(session))
        }) else {
            self.reject_subagent_call(
                parent_id,
                runtime_id,
                request,
                format!("There is no subagent of this task with session_id \"{session_id}\"."),
            );
            return;
        };
        // A settled child still owes its report while that goes to a file.
        let busy = self.subagents.pending.contains_key(&child)
            || self.submission_preparations.contains(&child)
            || self
                .state
                .sessions
                .iter()
                .any(|session| session.id == child && session.is_busy());
        if busy {
            let background = self
                .subagents
                .pending
                .get(&child)
                .is_some_and(|call| call.request_id.is_none());
            let can_steer = self
                .state
                .sessions
                .iter()
                .find(|session| session.id == child)
                .is_some_and(|session| self.session_can_steer(session));
            if background && can_steer {
                // The steering turn now owns the report: it must hold open
                // for it, and delivery must not drop it as a stale turn's.
                if let Some(call) = self.subagents.pending.get_mut(&child) {
                    call.parent_turn = delegator.turn;
                    call.runtime_id = runtime_id;
                    call.call_ids.extend(request.call_id.clone());
                    call.asked.push(request.prompt.clone());
                }
                self.link_resumed_call(child, request.call_id);
                if let Some(runtime) = self.runtimes.get_mut(&child) {
                    runtime.driver.steer(request.prompt.clone());
                    runtime
                        .pending_steers
                        .push_back(ComposerSubmission::plain(request.prompt));
                }
                self.answer_subagent_call(
                    parent_id,
                    runtime_id,
                    request.request_id,
                    Self::running_result(child),
                );
                self.save();
                cx.notify();
            } else {
                self.reject_subagent_call(
                    parent_id,
                    runtime_id,
                    request,
                    "That subagent is still working. Its result will arrive when it finishes."
                        .to_owned(),
                );
            }
            return;
        }
        if self.live_subagents_for(parent_id) >= MAX_LIVE_SUBAGENTS {
            let reason = self.too_many_subagents();
            self.reject_subagent_call(parent_id, runtime_id, request, reason);
            return;
        }
        let background = request.background;
        if let Some(origin) = self
            .state
            .session_mut(child)
            .and_then(|session| session.subagent.as_mut())
        {
            origin.background = background;
            origin.delivered = false;
        }
        self.link_resumed_call(child, request.call_id.clone());
        if let Some(run) = delegator.run
            && background
        {
            self.expect_run_report(run);
        }
        self.subagents.pending.insert(
            child,
            PendingSubagentCall {
                parent: delegator.task,
                parent_turn: delegator.turn,
                run: delegator.run,
                runtime_id,
                request_id: (!background).then(|| request.request_id.clone()),
                call_ids: request.call_id.into_iter().collect(),
                long_report: None,
                asked: Vec::new(),
                earlier_report: None,
                earlier_user_messages: Vec::new(),
            },
        );
        if !background {
            self.schedule_subagent_promotion(
                delegator.provider,
                child,
                request.request_id.clone(),
                cx,
            );
        }
        self.submit_submission_for_session(child, ComposerSubmission::plain(request.prompt), cx);
        if background {
            self.answer_subagent_call(
                parent_id,
                runtime_id,
                request.request_id,
                Self::running_result(child),
            );
        }
        cx.notify();
    }

    /// `/agent <task>`: start a subagent for the selected task without a
    /// model turn. Its report reaches the task as a message, so this works
    /// for every provider. Returns whether the composer text was consumed.
    pub(super) fn launch_agent_command(
        &mut self,
        agent_name: &str,
        task: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(parent) = self
            .selected_session()
            .filter(|session| !session.is_child() && !session.is_group())
            .map(|session| session.id)
            .and_then(|id| self.delegator(id))
        else {
            return false;
        };
        let Some(agent) = self
            .state
            .subagents
            .iter()
            .find(|agent| {
                agent.name == agent_name
                    && agent.enabled
                    && self.subagent_is_available(agent, parent.provider)
            })
            .cloned()
        else {
            return false;
        };
        if self.live_subagents_for(parent.caller) >= MAX_LIVE_SUBAGENTS {
            self.show_toast(tr!("subagent.too_many", count = MAX_LIVE_SUBAGENTS));
            return true;
        }
        let description = single_line_label(task).chars().take(60).collect::<String>();
        self.launch_subagent(
            &parent,
            &agent,
            NewSubagent {
                parent_turn: None,
                description: &description,
                call_id: None,
                prompt: task.to_owned(),
                request_id: None,
                runtime_id: None,
            },
            cx,
        );
        true
    }

    /// Agents `/name <task>` can launch for the selected task: every enabled,
    /// available agent, whatever the task's provider, since the app runs the
    /// child itself. A command of the same name already in `commands` wins.
    pub(super) fn agent_slash_commands(
        &self,
        commands: &[crate::composer_complete::SlashCommand],
    ) -> Vec<crate::composer_complete::SlashCommand> {
        let Some(provider) = self
            .selected_session()
            .filter(|session| !session.is_child() && !session.is_group())
            .map(|session| session.provider)
        else {
            return Vec::new();
        };
        self.state
            .subagents
            .iter()
            .filter(|agent| agent.enabled && self.subagent_is_available(agent, provider))
            .filter(|agent| !commands.iter().any(|command| command.name == agent.name))
            .map(|agent| crate::composer_complete::SlashCommand {
                name: agent.name.clone(),
                description: agent.description.clone(),
                scope: crate::composer_complete::CommandScope::Raku,
                argument_hint: Some(tr!("subagent.command_hint")),
                template: None,
            })
            .collect()
    }

    /// `/name <task>` naming an agent in the slash index runs it in the
    /// background. A bare `/name` is left for the user to finish.
    pub(super) fn execute_agent_command(&mut self, prompt: &str, cx: &mut Context<Self>) -> bool {
        let Some((name, task)) = parse_agent_command(prompt) else {
            return false;
        };
        let is_agent = self.slash_command_index.iter().any(|command| {
            command.name == name && command.scope == crate::composer_complete::CommandScope::Raku
        }) && self.state.subagents.iter().any(|agent| agent.name == name);
        if !is_agent || !self.launch_agent_command(name, task, cx) {
            return false;
        }
        self.composer.update(cx, |input, cx| input.clear(cx));
        true
    }

    fn schedule_subagent_promotion(
        &self,
        parent_provider: ProviderKind,
        child: Uuid,
        request_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(limit) = foreground_subagent_limit(parent_provider) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(limit).await;
            let _ = this.update(cx, |raku, cx| {
                raku.promote_subagent_call(child, &request_id, cx);
            });
        })
        .detach();
    }

    /// Promote one still-blocking subagent call to the background if its
    /// `request_id` is still the active blocked call (used before a provider's
    /// hard tool-call deadline expires).
    fn promote_subagent_call(
        &mut self,
        child: Uuid,
        expected_request_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some((caller, run, runtime_id, request_id)) = self
            .subagents
            .pending
            .get_mut(&child)
            .filter(|call| call.request_id.as_deref() == Some(expected_request_id))
            .and_then(|call| {
                Some((
                    call.caller(),
                    call.run,
                    call.runtime_id,
                    call.request_id.take()?,
                ))
            })
        else {
            return;
        };
        // Before the answer, which may be all the run's model waits for.
        if let Some(run) = run {
            self.expect_run_report(run);
        }
        if let Some(origin) = self
            .state
            .session_mut(child)
            .and_then(|session| session.subagent.as_mut())
        {
            origin.background = true;
        }
        self.answer_subagent_call(caller, runtime_id, request_id, Self::running_result(child));
        self.save();
        cx.notify();
    }

    /// The user is talking to `parent` while its model waits on subagents.
    /// Answer those calls as running so the model can respond now; the
    /// reports arrive later as messages.
    pub(super) fn promote_subagent_calls(&mut self, parent: Uuid) {
        let promoted = self
            .subagents
            .pending
            .iter_mut()
            .filter(|(_, call)| {
                call.parent == parent && call.run.is_none() && call.request_id.is_some()
            })
            .filter_map(|(child, call)| Some((*child, call.runtime_id, call.request_id.take()?)))
            .collect::<Vec<_>>();
        for (child, runtime_id, request_id) in promoted {
            if let Some(origin) = self
                .state
                .session_mut(child)
                .and_then(|session| session.subagent.as_mut())
            {
                origin.background = true;
            }
            self.answer_subagent_call(parent, runtime_id, request_id, Self::running_result(child));
        }
    }

    /// Whether `parent`'s model is blocked on a subagent call right now.
    pub(super) fn has_blocking_subagent_calls(&self, parent: Uuid) -> bool {
        self.subagents
            .pending
            .values()
            .any(|call| call.parent == parent && call.run.is_none() && call.request_id.is_some())
    }

    pub(super) fn awaiting_subagent_reports(&self, session: &AgentSession) -> bool {
        self.subagents
            .pending
            .values()
            .any(|call| call.holds_turn(session))
    }

    fn deliver_subagent_report(
        &mut self,
        parent: Uuid,
        parent_turn: Option<Uuid>,
        child: Uuid,
        outcome: SubagentOutcome,
        report: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(label) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == child)
            .and_then(|session| session.subagent.as_ref())
            .map(|origin| format!("{} · {}", origin.agent, origin.description))
        else {
            return;
        };
        let submission = ComposerSubmission {
            prompt: subagent_result(Some(child), outcome, report),
            display_content: Some(label),
            attachments: Vec::new(),
            tokens: Vec::new(),
            reply_to: None,
            route: None,
        };
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == parent)
        else {
            return;
        };
        if parent_turn.is_some() && (session.active_turn_id() != parent_turn || !session.is_busy())
        {
            // A stopped or failed turn cannot be woken by a late report.
            // The child's transcript remains available from its tool row.
            return;
        }
        let waiting = self.awaiting_subagent_reports(session);
        let steer = self.session_can_steer(session);
        if let Some(runtime) = self.runtimes.get_mut(&parent) {
            let parked = runtime.subagent_handoff.parked;
            if parent_turn.is_some() {
                // The turn's own delegation: it continues the turn, either
                // steered in now or batched into the continuation prompt.
                if parked || !steer {
                    runtime.subagent_handoff.reports.push(submission);
                    if parked
                        && !waiting
                        && !runtime.has_pending_report_steer()
                        && let Some(session) = self.state.session_mut(parent)
                    {
                        runtime.resume_subagent_wait(session, None);
                    }
                } else {
                    runtime
                        .subagent_handoff
                        .delegated_steers
                        .insert(submission.prompt.clone());
                    runtime.driver.steer(submission.prompt.clone());
                    runtime.pending_steers.push_back(submission);
                }
                return;
            }
            // An `/agent` report is independent of any turn and never held
            // for one. A parked turn's model is idle, so the report wakes it
            // like user input would.
            if parked {
                let prompt = submission.prompt.clone();
                let unsent = match self.state.session_mut(parent) {
                    Some(session) => {
                        runtime.resume_subagent_wait(session, Some((submission, prompt)))
                    }
                    None => Some(submission),
                };
                if let Some(submission) = unsent {
                    self.enqueue_follow_up_submission(parent, submission, cx);
                }
                return;
            }
            if steer {
                runtime.driver.steer(submission.prompt.clone());
                runtime.pending_steers.push_back(submission);
                return;
            }
        }
        self.submit_submission_for_session(parent, submission, cx);
    }

    /// What a settled child reports to its task. A long report is first put
    /// in a file, off the UI thread; reconciling resumes once it is there.
    fn settled_subagent_report(&mut self, child_id: Uuid, cx: &mut Context<Self>) -> SettledReport {
        let (Some(child), Some(call)) = (
            self.state
                .sessions
                .iter()
                .find(|session| session.id == child_id),
            self.subagents.pending.get_mut(&child_id),
        ) else {
            return SettledReport::Gone;
        };
        let (turn, turn_count, report) = match call.settle(child) {
            SettledStep::Ready(outcome, report) => return SettledReport::Ready(outcome, report),
            SettledStep::Storing => return SettledReport::Storing,
            SettledStep::Store {
                turn,
                turn_count,
                report,
            } => (turn, turn_count, report),
        };
        let root = self
            .workspace_path_for_session(child)
            .map(Path::to_path_buf);
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let report = cx
                .background_executor()
                .spawn(async move {
                    let stored = root
                        .ok_or_else(|| anyhow::anyhow!("its project is gone"))
                        .and_then(|root| {
                            workspace.request(
                                raku_client::WorkspaceOperation::StoreSubagentReport {
                                    root,
                                    child: child_id,
                                    turn: turn_count,
                                    report: report.clone(),
                                },
                            )
                        });
                    handed_over_report(report, stored)
                })
                .await;
            let _ = raku.update(cx, |raku, cx| {
                if raku
                    .subagents
                    .pending
                    .get_mut(&child_id)
                    .is_some_and(|call| call.report_stored(turn, report))
                {
                    raku.reconcile_subagents(cx);
                }
            });
        })
        .detach();
        SettledReport::Storing
    }

    /// Whether a settled child's report is held back: it is on its way to a
    /// file, or the child may have a late request to answer first. A new turn
    /// would take its place, so messages to the child queue until then.
    pub(super) fn subagent_report_is_held(&self, child: Uuid) -> bool {
        self.subagents
            .pending
            .get(&child)
            .is_some_and(PendingSubagentCall::is_storing)
            || self.subagent_awaits_late_request(child)
    }

    fn subagent_awaits_late_request(&self, child_id: Uuid) -> bool {
        let (Some(call), Some(runtime)) = (
            self.subagents.pending.get(&child_id),
            self.runtimes.get(&child_id),
        ) else {
            return false;
        };
        !runtime.pending_steers.is_empty()
            && self
                .state
                .sessions
                .iter()
                .find(|session| session.id == child_id)
                .is_some_and(|child| call.awaits_late_request(child, &runtime.pending_steers))
    }

    /// Whether a settled child still owes its report, so that its queued
    /// messages wait: the turn they start would replace it. A request from
    /// the task's own model does not wait, as its answer belongs to the
    /// report.
    pub(super) fn subagent_report_comes_first(&mut self, child_id: Uuid) -> bool {
        // Another request may follow; they are taken up one at a time.
        if self.subagent_awaits_late_request(child_id) {
            return true;
        }
        let Some(call) = self.subagents.pending.get_mut(&child_id) else {
            return false;
        };
        self.state
            .session_mut(child_id)
            .is_some_and(|child| !call.take_up_queued_request(child))
    }

    /// Remember that the message just queued on a starting child is meant for
    /// the turn being started.
    pub(super) fn steer_last_queued_once_started(&mut self, child_id: Uuid) {
        if let Some(early) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == child_id)
            .and_then(|session| {
                Some(EarlyMessage {
                    child: child_id,
                    turn: session.active_turn_id()?,
                    message: session.queued_messages.last()?.id,
                })
            })
        {
            self.subagents.early_messages.push(early);
        }
    }

    /// Steer the messages sent to children while they started, now that some
    /// may have. One whose provider cannot steer stays queued.
    pub(super) fn steer_started_subagents(&mut self, cx: &mut Context<Self>) {
        for early in std::mem::take(&mut self.subagents.early_messages) {
            let Some(child) = self
                .state
                .sessions
                .iter()
                .find(|session| session.id == early.child)
            else {
                continue;
            };
            match early_message_step(child, early, self.session_can_steer(child)) {
                EarlyMessageStep::Wait => self.subagents.early_messages.push(early),
                EarlyMessageStep::Steer => {
                    self.steer_queued_message(early.child, early.message, cx);
                }
                EarlyMessageStep::LeaveQueued => {}
            }
        }
    }

    /// Whether nothing waits for the report of `child` any more: the task, or
    /// the scheduled run, that blocks on it is over.
    pub(super) fn subagent_is_abandoned(&self, child: Uuid) -> bool {
        self.subagents.pending.get(&child).is_some_and(|call| {
            call.is_abandoned(match call.run {
                Some(run) => self.acting_run(run).is_some(),
                None => self
                    .state
                    .sessions
                    .iter()
                    .any(|session| session.id == call.parent && session.is_busy()),
            })
        })
    }

    /// Makes sure a stopped child of a scheduled run does not start again. A
    /// request of the run that came too late for the child's turn would
    /// otherwise come back and run as its next one. The user can still
    /// continue the child: its conversation stays.
    fn retire_run_subagent(&mut self, child_id: Uuid, asked: &[String]) {
        self.reset_session_runtime(child_id);
        if let Some(child) = self.state.session_mut(child_id) {
            child
                .queued_messages
                .retain(|queued| !asked.iter().any(|ask| same_message(ask, &queued.content)));
        }
    }

    /// Start queued delegations and settle the subagents that finished.
    /// Cheap when nothing is pending, and safe to call from any path that
    /// changes a session's status.
    pub(super) fn reconcile_subagents(&mut self, cx: &mut Context<Self>) {
        if self.subagents.reconciling || !self.subagents.has_work() {
            return;
        }
        self.subagents.reconciling = true;
        for (parent, runtime_id, request) in std::mem::take(&mut self.subagents.requests) {
            self.start_subagent(parent, runtime_id, request, cx);
        }
        let children = self.subagents.pending.keys().copied().collect::<Vec<_>>();
        let mut settled = false;
        let mut resumed_queue = false;
        for child_id in children {
            if !self.subagents.pending.contains_key(&child_id) {
                continue;
            }
            let child_busy = self
                .state
                .sessions
                .iter()
                .any(|session| session.id == child_id && session.is_busy());
            let step = child_step(
                self.subagent_is_abandoned(child_id),
                self.submission_preparations.contains(&child_id),
                child_busy,
                self.subagent_awaits_late_request(child_id),
            );
            let report = match step {
                ChildStep::Wait => continue,
                ChildStep::Stop => {
                    // Still pending while it stops: until then it counts as
                    // unattended, and what it asks for is declined.
                    if child_busy {
                        self.cancel_session_turn(child_id, cx);
                    }
                    None
                }
                ChildStep::Settle => match self.settled_subagent_report(child_id, cx) {
                    SettledReport::Ready(outcome, report) => Some((outcome, report)),
                    SettledReport::Storing => continue,
                    SettledReport::Gone => None,
                },
            };
            let Some(call) = self.subagents.pending.remove(&child_id) else {
                continue;
            };
            settled = true;
            // Messages held back while the report was stored start now.
            resumed_queue |= self.pending_queue_drains.contains(&child_id);
            let caller = call.caller();
            let run = call.run;
            match (call.request_id, report) {
                _ if step == ChildStep::Stop => {
                    if run.is_some() {
                        self.retire_run_subagent(child_id, &call.asked);
                    }
                }
                (Some(request_id), Some((outcome, report))) => {
                    self.answer_subagent_call(
                        caller,
                        call.runtime_id,
                        request_id,
                        subagent_result(Some(child_id), outcome, &report),
                    );
                }
                (Some(request_id), None) => {
                    self.answer_subagent_call(
                        caller,
                        call.runtime_id,
                        request_id,
                        deleted_result(),
                    );
                }
                (None, report) if run.is_some() => {
                    let result = report.map_or_else(deleted_result, |(outcome, report)| {
                        subagent_result(Some(child_id), outcome, &report)
                    });
                    self.deliver_run_report(caller, result);
                }
                (None, Some((outcome, report))) => {
                    self.deliver_subagent_report(
                        call.parent,
                        call.parent_turn,
                        child_id,
                        outcome,
                        &report,
                        cx,
                    );
                }
                (None, None) => {}
            }
            if let Some(child) = self.state.session_mut(child_id) {
                let worked_seconds = last_turn_seconds(child, unix_time());
                if let Some(origin) = child.subagent.as_mut() {
                    origin.delivered = true;
                    for call_id in &call.call_ids {
                        origin.set_worked_seconds_for(call_id, worked_seconds);
                    }
                }
            }
        }
        self.subagents.reconciling = false;
        if resumed_queue {
            signal_event_pump(&self.event_wake_tx);
        }
        if settled {
            self.save();
            cx.notify();
        }
    }
}

mod description_draft;
pub(super) mod settings_page;

#[cfg(test)]
mod tests {
    use super::*;

    fn report(body: &str) -> ComposerSubmission {
        ComposerSubmission {
            display_content: Some("reviewer · Review".into()),
            ..ComposerSubmission::plain(subagent_result(
                Some(Uuid::new_v4()),
                SubagentOutcome::Completed,
                body,
            ))
        }
    }

    #[test]
    fn promoted_subagent_resumes_one_response_in_either_finish_order() {
        use TranscriptRowKind::*;

        for child_first in [false, true] {
            let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Antigravity);
            let turn = session.begin_turn("@reviewer review this");
            session.status = SessionStatus::Working;
            session.mark_active_turn_provider_started();
            let mut call = PendingSubagentCall {
                parent: session.id,
                parent_turn: Some(turn),
                run: None,
                runtime_id: None,
                request_id: Some("foreground".into()),
                call_ids: vec!["call".into()],
                long_report: None,
                asked: Vec::new(),
                earlier_report: None,
                earlier_user_messages: Vec::new(),
            };
            assert!(!call.holds_turn(&session));
            // The 165s promotion completes the MCP call while the child runs.
            call.request_id = None;
            assert!(call.holds_turn(&session));
            let tool = ActivityItem::new(
                Some("call".into()),
                ActivityKind::Tool,
                "subagent",
                None,
                true,
            )
            .with_tool_name(Some("subagent"))
            .with_output(Some(Raku::running_result(Uuid::new_v4())));
            push_transcript_activity(&mut session, tool, false);
            let activities = &session.transcript_blocks[0].activities;
            assert_eq!(
                activity_header_title(activities, false, None, true),
                "Running 1 subagent"
            );
            assert_eq!(
                activity_header_title(activities, false, None, false),
                "Ran 1 subagent"
            );
            session.push_message(MessageRole::Assistant, "Waiting for the review.");
            let mut handoff = SubagentHandoff::default();
            let result = report("Findings");
            if child_first {
                handoff.reports.push(result.clone());
                assert!(handoff.resume(&mut session, None).is_err());
            }
            assert!(handoff.park_on_finish(true, !child_first && call.holds_turn(&session)));
            session.status = SessionStatus::Background;
            let rows = folded_transcript_row_kinds(&session, &HashSet::new());
            assert_eq!(
                rows,
                [Message(0), TurnBlock(0), Message(1), WorkingIndicator]
            );
            if !child_first {
                assert!(handoff.resume(&mut session, None).is_err());
                handoff.reports.push(result.clone());
            }
            assert_eq!(handoff.resume(&mut session, None).ok(), Some(result.prompt));
            assert!(handoff.resume(&mut session, None).is_err());
            // Only the provider's start makes the continuation a native turn.
            assert_eq!(session.provider_turns_after(0), 1);
            assert!(handoff.confirm_continuation(&mut session));
            assert!(!handoff.confirm_continuation(&mut session));
            assert_eq!(session.status, SessionStatus::Working);
            assert_eq!(session.active_turn_id(), Some(turn));
            assert!(!message_starts_followup_turn(
                &session.messages,
                &session.turns,
                2
            ));
            session.push_message(MessageRole::Assistant, "Final review.");
            assert!(!handoff.park_on_finish(true, false));
            session.finish_active_turn(TurnStatus::Completed);
            session.status = SessionStatus::Idle;
            assert_eq!(session.turns.len(), 1);
            assert_eq!(session.provider_turns_after(0), 2);
            assert_eq!(session.provider_turns_through(1), 2);
            assert_eq!(session.provider_turns_after(1), 0);
            let rows = folded_transcript_row_kinds(&session, &HashSet::new());
            assert_eq!(
                rows,
                [
                    Message(0),
                    TurnBlock(0),
                    TurnFold(turn),
                    Message(3),
                    ResponseFooter(turn, 3)
                ]
            );
            assert_eq!(
                assistant_response_footer(&session, 3).as_deref(),
                Some("Final review.")
            );
            let expanded = folded_transcript_row_kinds(&session, &HashSet::from([turn]));
            assert!(expanded.contains(&Message(2)));
            let nav = transcript_navigation_turns(&session, &expanded);
            assert_eq!(nav.len(), 1);
            assert_eq!(nav[0].response, "Final review.");
        }
    }

    #[test]
    fn parallel_subagent_reports_share_a_wake_and_do_not_revive_stopped_turns() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let turn = session.begin_turn("Review");
        session.mark_active_turn_provider_started();
        let mut handoff = SubagentHandoff::default();
        handoff.reports = vec![report("one"), report("two")];
        assert!(!handoff.park_on_finish(false, true));
        assert!(handoff.park_on_finish(true, false));
        session.status = SessionStatus::Background;
        let prompt = handoff.resume(&mut session, None).unwrap();
        assert_eq!(
            prompt,
            format!(
                "{}\n\n{}",
                session.messages[1].content, session.messages[2].content
            )
        );
        assert!(handoff.confirm_continuation(&mut session));
        assert_eq!(session.provider_turns_after(0), 2);
        let mut call = PendingSubagentCall {
            parent: session.id,
            parent_turn: None,
            run: None,
            runtime_id: None,
            request_id: None,
            call_ids: Vec::new(),
            long_report: None,
            asked: Vec::new(),
            earlier_report: None,
            earlier_user_messages: Vec::new(),
        };
        assert!(!call.holds_turn(&session), "independent /agent command");
        call.parent_turn = Some(turn);
        assert!(call.holds_turn(&session));
        session.finish_active_turn(TurnStatus::Interrupted);
        assert!(!call.holds_turn(&session));
        session.begin_turn("Different task");
        assert!(!call.holds_turn(&session));
    }

    #[test]
    fn a_parked_turn_that_cannot_resume_hands_the_input_back() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("Review");
        session.mark_active_turn_provider_started();
        let mut handoff = SubagentHandoff::default();
        assert!(handoff.park_on_finish(true, true));
        // Parked, but the session has already left `Background`.
        session.status = SessionStatus::Waiting;
        let input = ComposerSubmission::plain("keep me".into());
        let unsent = handoff
            .resume(&mut session, Some((input, "keep me".into())))
            .expect_err("a non-background session cannot resume");
        assert_eq!(
            unsent.map(|(submission, _)| submission.prompt).as_deref(),
            Some("keep me")
        );
        assert!(handoff.parked);
        assert!(!handoff.continuation_pending);
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn a_report_opening_a_provider_started_turn_is_embedded_work() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        session.begin_turn("Start the review in the background");
        session.push_message(MessageRole::Assistant, "Started.");
        session.finish_active_turn(TurnStatus::Completed);
        // Claude re-enters on its own; a report is steered in before any text.
        session.begin_provider_turn();
        let steered = report("Findings");
        session.push_user_message_with_presentation(
            steered.prompt.clone(),
            steered.display_content.clone(),
            vec![],
        );
        assert!(is_embedded_report(&session.messages, &session.turns, 2));
        assert!(!message_starts_followup_turn(
            &session.messages,
            &session.turns,
            2
        ));
        session.finish_active_turn(TurnStatus::Completed);
        // A standalone `/agent` report opens a turn of its own.
        let standalone = report("Other findings");
        session.begin_turn_with_presentation(
            standalone.prompt,
            standalone.display_content,
            Vec::new(),
        );
        assert!(!is_embedded_report(&session.messages, &session.turns, 3));
        assert!(message_starts_followup_turn(
            &session.messages,
            &session.turns,
            3
        ));
    }

    #[test]
    fn a_subagent_never_runs_wider_than_its_task() {
        // Pi supports only Full access, so it cannot honour a Supervised task's
        // mode and must run read-only instead of widening.
        assert_eq!(
            subagent_access(false, ProviderKind::Pi, RuntimeMode::Ask),
            (side_chat::side_chat_runtime_mode(ProviderKind::Pi), true)
        );
        // A provider that supports the task's mode inherits it.
        assert_eq!(
            subagent_access(false, ProviderKind::Pi, RuntimeMode::FullAccess),
            (RuntimeMode::FullAccess, false)
        );
        assert_eq!(
            subagent_access(false, ProviderKind::Claude, RuntimeMode::AutoAcceptEdits),
            (RuntimeMode::AutoAcceptEdits, false)
        );
        // A read-only agent stays read-only whatever the task allows.
        assert!(subagent_access(true, ProviderKind::Claude, RuntimeMode::FullAccess).1);
    }

    #[test]
    fn agent_links_name_only_a_valid_agent() {
        let target = |name: &str| format!("{}{name}", md::render::AGENT_LINK_PREFIX);
        assert_eq!(agent_link_name(&target("explore")), Some("explore"));
        assert_eq!(agent_link_name(&target("review-bot")), Some("review-bot"));
        assert_eq!(agent_link_name(&target("Explore")), None);
        assert_eq!(agent_link_name(&target("")), None);
        assert_eq!(agent_link_name("https://example.com"), None);
        assert_eq!(agent_link_name("raku-agent"), None);
    }

    fn child_of(parent: &AgentSession, call_id: &str) -> AgentSession {
        let mut child = AgentSession::new(parent.project_id, ProviderKind::Pi);
        child.subagent = Some(SubagentOrigin {
            parent_session_id: parent.id,
            call_id: Some(call_id.to_owned()),
            agent: "explore".into(),
            description: "Find callers".into(),
            read_only: true,
            background: false,
            delivered: false,
            worked_seconds: None,
            resumed_calls: Vec::new(),
            scheduled_run: None,
        });
        child
    }

    #[test]
    fn subagents_index_by_parent_and_call_and_stay_out_of_task_lists() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        let mut child = child_of(&parent, "call-1");
        child.push_message(MessageRole::User, "find callers");
        let index = build_subagent_index(&[parent.clone(), child.clone()]);
        assert_eq!(index.by_parent.get(&parent.id), Some(&vec![child.id]));
        assert_eq!(
            index.by_call.get(&(parent.id, "call-1".to_owned())),
            Some(&child.id)
        );
        assert!(child.is_child());
        assert!(!child.is_listed_task());
        assert!(!child.is_task_draft());
        assert_eq!(child.parent_session(), Some(parent.id));
    }

    #[test]
    fn the_first_prompt_hides_everything_but_the_task() {
        let prompt = subagent_prompt("Be terse.", "Find every caller of foo.");
        assert!(prompt.starts_with(crate::model::SUBAGENT_PROMPT_PREFIX));
        assert!(prompt.contains("Be terse."));
        assert_eq!(
            crate::model::subagent_task(&prompt),
            "Find every caller of foo."
        );
        let bare = subagent_prompt("  ", "Do it.");
        assert_eq!(crate::model::subagent_task(&bare), "Do it.");
    }

    #[test]
    fn a_background_answer_names_the_child_and_parses_as_running() {
        let child = Uuid::new_v4();
        let text = Raku::running_result(child);
        let parsed = crate::model::parse_subagent_result(&text).expect("a result envelope");
        assert_eq!(parsed.outcome, SubagentOutcome::Running);
        assert_eq!(parsed.session_id, Some(child));
    }

    #[test]
    fn agent_commands_need_a_name_and_a_task() {
        assert_eq!(
            parse_agent_command("  /explore find the parser \n"),
            Some(("explore", "find the parser"))
        );
        assert_eq!(parse_agent_command("/explore"), None);
        assert_eq!(parse_agent_command("/explore   "), None);
        assert_eq!(parse_agent_command("explore find"), None);
        assert_eq!(parse_agent_command("/Explore find"), None);
    }

    #[test]
    fn a_child_that_never_ran_reports_a_failure() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        let child = child_of(&parent, "call-1");
        let (outcome, _) = subagent_report(&child);
        assert_eq!(outcome, SubagentOutcome::Failed);
    }

    fn settled_child(parent: &AgentSession, report: &str) -> AgentSession {
        let mut child = child_of(parent, "call-1");
        child.begin_turn("write it up");
        child.push_message(MessageRole::Assistant, report);
        child.finish_active_turn(TurnStatus::Completed);
        child
    }

    fn call_for(parent: &AgentSession) -> PendingSubagentCall {
        PendingSubagentCall {
            parent: parent.id,
            parent_turn: None,
            run: None,
            runtime_id: None,
            request_id: Some("call".into()),
            call_ids: vec!["call-1".into()],
            long_report: None,
            asked: Vec::new(),
            earlier_report: None,
            earlier_user_messages: Vec::new(),
        }
    }

    #[test]
    fn a_scheduled_run_is_answered_itself_and_never_holds_a_turn_of_its_task() {
        let mut parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        parent.begin_turn("hello");
        let mut call = call_for(&parent);
        assert_eq!(call.caller(), parent.id);

        let run = Uuid::new_v4();
        call.run = Some(run);
        assert_eq!(call.caller(), run);
        assert_eq!(call.parent, parent.id);
        call.request_id = None;
        assert!(!call.holds_turn(&parent));
    }

    #[test]
    fn a_child_is_abandoned_once_nobody_will_read_its_report() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut call = call_for(&parent);
        assert!(!call.is_abandoned(true));
        assert!(call.is_abandoned(false), "its task stopped waiting");
        call.request_id = None;
        assert!(!call.is_abandoned(false), "the task reads it later");
        call.run = Some(Uuid::new_v4());
        assert!(!call.is_abandoned(true));
        assert!(call.is_abandoned(false), "a finished run never does");
    }

    #[test]
    fn an_abandoned_child_stops_as_soon_as_it_can_be_stopped() {
        // Neither a turn nor a late request keeps it going.
        for (busy, late) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(child_step(true, true, busy, late), ChildStep::Wait);
            assert_eq!(child_step(true, false, busy, late), ChildStep::Stop);
        }
        assert_eq!(child_step(false, false, false, false), ChildStep::Settle);
        assert_eq!(child_step(false, true, false, false), ChildStep::Wait);
        assert_eq!(child_step(false, false, true, false), ChildStep::Wait);
        assert_eq!(child_step(false, false, false, true), ChildStep::Wait);
    }

    #[test]
    fn a_run_and_its_task_cannot_continue_each_others_subagents() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let run = Uuid::new_v4();
        let delegator = |task, run: Option<Uuid>| Delegator {
            caller: run.unwrap_or(task),
            task,
            run,
            turn: None,
            provider: ProviderKind::Claude,
            model: None,
            reasoning_effort: None,
            mode: RuntimeMode::default(),
        };
        let of_task = child_of(&parent, "call-1");
        let mut of_run = child_of(&parent, "call-2");
        of_run.subagent.as_mut().unwrap().scheduled_run = Some(run);

        assert!(delegator(parent.id, None).owns(&of_task));
        assert!(!delegator(parent.id, None).owns(&of_run));
        assert!(delegator(parent.id, Some(run)).owns(&of_run));
        assert!(!delegator(parent.id, Some(run)).owns(&of_task));
        let next_run = delegator(parent.id, Some(Uuid::new_v4()));
        assert!(!next_run.owns(&of_run));
        assert!(!delegator(Uuid::new_v4(), None).owns(&of_task));
        assert!(!delegator(parent.id, None).owns(&parent));
    }

    fn working_child(parent: &AgentSession, activity: ActivityItem) -> AgentSession {
        let mut child = child_of(parent, "call-1");
        child.begin_turn("look");
        child.status = SessionStatus::Working;
        child.turns[0].started_at = 1_000;
        push_transcript_activity(&mut child, activity, false);
        child
    }

    #[test]
    fn a_tool_row_says_what_its_subagent_does_and_for_how_long() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut read = ActivityItem::new(
            Some("read".into()),
            ActivityKind::FileRead,
            "Read",
            None,
            false,
        );
        read.display_target = Some("/repo/src/theme.rs".into());
        let mut child = working_child(&parent, read);
        let working = |action: &str, seconds| SubagentRowStatus::Working {
            action: action.into(),
            seconds,
        };
        assert_eq!(
            subagent_row_status(&child, "call-1", true, false, 1_012),
            working("Reading theme.rs", 12)
        );
        assert_eq!(
            subagent_row_status(&child, "call-1", true, true, 1_012),
            working("Needs approval", 12)
        );
        // Between two actions the last one stays, so the row does not flicker.
        child.transcript_blocks[0].activities[0].complete = true;
        assert_eq!(
            subagent_row_status(&child, "call-1", true, false, 1_013),
            working("Read theme.rs", 13)
        );
        // Writing its answer: nothing to name.
        child.push_message(MessageRole::Assistant, "The theme");
        assert_eq!(
            subagent_row_status(&child, "call-1", true, false, 1_014),
            working("Running", 14)
        );
        // Its report is still being stored: the time stands still.
        child.finish_active_turn(TurnStatus::Completed);
        child.turns[0].completed_at = Some(1_020);
        assert_eq!(
            subagent_row_status(&child, "call-1", true, false, 1_090),
            working("Running", 20)
        );
        assert_eq!(last_turn_seconds(&child, 1_090), Some(20));

        // Settled: from the origin, as an unopened session has no turns.
        child.turns.clear();
        child.detail_loaded = false;
        assert_eq!(
            subagent_row_status(&child, "call-1", false, false, 2_000),
            SubagentRowStatus::Settled(None)
        );
        child.subagent.as_mut().unwrap().worked_seconds = Some(20);
        assert_eq!(
            subagent_row_status(&child, "call-1", false, false, 2_000),
            SubagentRowStatus::Settled(Some(20))
        );
    }

    #[test]
    fn each_call_of_a_resumed_subagent_has_its_own_row_state() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut child = child_of(&parent, "call-1");
        let origin = child.subagent.as_mut().unwrap();
        origin.set_worked_seconds_for("call-1", Some(20));
        origin.resumed_calls.push(SubagentCall {
            call_id: "call-2".into(),
            worked_seconds: None,
        });

        // Both rows open the child, but only for its own task.
        let index = build_subagent_index(std::slice::from_ref(&child));
        for call in ["call-1", "call-2"] {
            assert_eq!(
                index.by_call.get(&(parent.id, call.to_owned())),
                Some(&child.id)
            );
        }
        assert!(
            !index
                .by_call
                .contains_key(&(Uuid::new_v4(), "call-2".to_owned()))
        );
        assert_eq!(index.by_parent[&parent.id], [child.id]);

        // The second run works; the first keeps the time it took.
        child.begin_turn("and the tests?");
        child.status = SessionStatus::Working;
        child.turns[0].started_at = 1_000;
        assert_eq!(
            subagent_row_status(&child, "call-1", false, false, 1_007),
            SubagentRowStatus::Settled(Some(20))
        );
        assert_eq!(
            subagent_row_status(&child, "call-2", true, false, 1_007),
            SubagentRowStatus::Working {
                action: "Running".into(),
                seconds: 7
            }
        );

        child
            .subagent
            .as_mut()
            .unwrap()
            .set_worked_seconds_for("call-2", Some(9));
        for (call, seconds) in [("call-1", Some(20)), ("call-2", Some(9)), ("other", None)] {
            assert_eq!(
                subagent_row_status(&child, call, false, false, 2_000),
                SubagentRowStatus::Settled(seconds)
            );
        }
    }

    #[test]
    fn a_long_command_is_cut_to_one_short_line() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let action = |command: &str| {
            let mut run = ActivityItem::new(
                Some("run".into()),
                ActivityKind::Command,
                "Command",
                None,
                false,
            );
            run.display_target = Some(command.into());
            components::live_activity_name(&working_child(&parent, run)).unwrap()
        };
        assert_eq!(action("cargo test"), "Running cargo test");
        assert_eq!(action("cat <<'E'\nline\nE"), "Running cat <<'E'…");
        let long = action(&"字".repeat(500));
        assert_eq!(long.chars().count(), 49);
        assert!(long.ends_with('…'));
    }

    /// What one visible row costs a frame:
    /// `cargo test -p raku --release subagent_row_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn subagent_row_cost() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        for bytes in [40, 10_000] {
            let mut sessions = (0..2_000)
                .map(|_| AgentSession::new(parent.project_id, ProviderKind::Claude))
                .collect::<Vec<_>>();
            let mut run = ActivityItem::new(
                Some("run".into()),
                ActivityKind::Command,
                "Command",
                None,
                false,
            );
            run.display_target = Some("x".repeat(bytes));
            let mut child = working_child(&parent, run);
            // A long run: the lookup must not depend on what came before.
            for index in 0..500 {
                let mut done = ActivityItem::new(
                    Some(format!("done-{index}")),
                    ActivityKind::FileRead,
                    "Read",
                    None,
                    true,
                );
                done.display_target = Some("/repo/src/theme.rs".into());
                child.transcript_blocks[0].activities.insert(0, done);
            }
            let id = child.id;
            sessions.push(child);
            let rounds = 5_000;
            let started = Instant::now();
            for now in 0..rounds {
                let child = sessions.iter().find(|session| session.id == id).unwrap();
                std::hint::black_box(subagent_row_status(
                    child,
                    "call-1",
                    true,
                    false,
                    1_000 + now,
                ));
            }
            println!(
                "{bytes}-byte command, 2,001 sessions: {:?} per row",
                started.elapsed() / rounds as u32
            );
        }
    }

    #[test]
    fn a_short_report_is_handed_over_at_once() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut call = call_for(&parent);
        assert_eq!(
            call.settle(&settled_child(&parent, "done")),
            SettledStep::Ready(SubagentOutcome::Completed, "done".into())
        );
        assert!(!call.is_storing());
    }

    #[test]
    fn a_long_report_is_stored_once_and_then_handed_over() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut call = call_for(&parent);
        let long = "line\n".repeat(3_000);
        let mut child = settled_child(&parent, &long);
        let SettledStep::Store {
            turn,
            turn_count,
            report,
        } = call.settle(&child)
        else {
            panic!("a long report goes to a file");
        };
        assert_eq!((turn_count, report.as_str()), (1, long.as_str()));

        // Asking again neither stores it twice nor reads the report, even
        // when a steer moves the call to the background meanwhile.
        child.messages.clear();
        assert!(call.is_storing());
        assert_eq!(call.settle(&child), SettledStep::Storing);
        call.request_id = None;
        assert_eq!(call.settle(&child), SettledStep::Storing);

        // Only the turn being waited for is taken, and only once.
        assert!(!call.report_stored(Uuid::new_v4(), "other".into()));
        assert!(call.is_storing());
        assert!(call.report_stored(turn, "excerpt".into()));
        assert!(!call.report_stored(turn, "again".into()));
        assert!(!call.is_storing());
        assert_eq!(
            call.settle(&child),
            SettledStep::Ready(SubagentOutcome::Completed, "excerpt".into())
        );

        // A later turn's report is its own.
        child.begin_turn("and now briefly");
        child.push_message(MessageRole::Assistant, "short");
        child.finish_active_turn(TurnStatus::Completed);
        assert_eq!(
            call.settle(&child),
            SettledStep::Ready(SubagentOutcome::Completed, "short".into())
        );
    }

    #[test]
    fn a_report_that_could_not_be_stored_is_handed_over_whole() {
        let long = "line\n".repeat(3_000);
        let stored = raku_client::WorkspaceResult::SubagentReportStored {
            path: "/work/.raku/reports/a-1.md".into(),
        };
        let excerpt = handed_over_report(long.clone(), Ok(stored));
        assert!(excerpt.contains("/work/.raku/reports/a-1.md"));
        assert!(excerpt.len() < long.len() / 2);
        for failed in [
            Err(anyhow::anyhow!("disk full")),
            Ok(raku_client::WorkspaceResult::Ack),
        ] {
            assert_eq!(handed_over_report(long.clone(), failed), long);
        }
    }

    #[test]
    fn a_stopped_subagent_hands_over_what_it_had_written() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut child = settled_child(&parent, "the first run's report");
        let stop = |child: &mut AgentSession| {
            child.finish_active_turn(TurnStatus::Interrupted);
            subagent_report(child)
        };

        // Nothing written: neither the earlier run nor Raku's own
        // placeholder passes for this run's work.
        child.begin_turn("look again");
        child.push_message(MessageRole::Assistant, tr!("session.stopped"));
        assert_eq!(
            stop(&mut child),
            (
                SubagentOutcome::Cancelled,
                "The subagent was stopped before it finished.".into()
            )
        );

        child.begin_turn("once more");
        child.push_message(MessageRole::Assistant, "The bug is in `a.rs`.\n");
        child.push_message(MessageRole::User, "check b.rs too");
        child.push_message(MessageRole::Assistant, "  ");
        child.push_message(MessageRole::Assistant, "And in `b.rs` the lo");
        child.push_message(MessageRole::Assistant, tr!("session.stopped"));
        let (outcome, report) = stop(&mut child);
        assert_eq!(outcome, SubagentOutcome::Cancelled);
        let (note, written) = report.split_once("\n\n").unwrap();
        assert!(note.contains("incomplete"));
        assert_eq!(written, "The bug is in `a.rs`.\n\nAnd in `b.rs` the lo");

        // A long one goes to a file like any report, and keeps the note.
        child.begin_turn("everything");
        child.push_message(MessageRole::Assistant, "line\n".repeat(3_000));
        stop(&mut child);
        let SettledStep::Store { report, .. } = call_for(&parent).settle(&child) else {
            panic!("a long report goes to a file");
        };
        let excerpt = crate::model::subagent_report_excerpt(&report, Path::new("/repo/report.md"));
        assert!(excerpt.starts_with("The subagent was stopped before it finished"));
    }

    #[test]
    fn a_steer_neither_hides_the_answer_before_it_nor_goes_unmentioned() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let run = |messages: &[(MessageRole, &str)]| {
            let mut child = settled_child(&parent, "the first run's report");
            child.begin_turn("look again");
            for (role, text) in messages {
                child.push_message(*role, *text);
            }
            child.finish_active_turn(TurnStatus::Completed);
            child
        };
        use MessageRole::{Assistant, User};

        // Nothing follows the steer, so the answer before it stands.
        let child = run(&[(Assistant, "All good."), (User, "skip a.rs\nand b.rs")]);
        let noted = |quote: &str, report: &str| {
            SettledStep::Ready(
                SubagentOutcome::Completed,
                format!(
                    "While the subagent worked, the user told it:\n\n{quote}\n\n\
                     Its report:\n\n{report}"
                ),
            )
        };
        let note = "> skip a.rs\n> and b.rs";
        assert_eq!(call_for(&parent).settle(&child), noted(note, "All good."));

        // What follows it is the answer.
        let child = run(&[
            (Assistant, "Looking."),
            (User, "skip a.rs\nand b.rs"),
            (Assistant, "Only c.rs matters."),
        ]);
        let noted_answer = noted(note, "Only c.rs matters.");
        assert_eq!(call_for(&parent).settle(&child), noted_answer);

        // The model knows what it asked itself.
        let mut call = call_for(&parent);
        call.asked.push("skip a.rs\nand b.rs ".into());
        assert_eq!(
            call.settle(&child),
            SettledStep::Ready(SubagentOutcome::Completed, "Only c.rs matters.".into())
        );

        // An earlier run's report never passes for this run's.
        let child = run(&[(User, "hello?")]);
        assert_eq!(subagent_report(&child).0, SubagentOutcome::Failed);

        // The note stays out of the file, but goes over with its excerpt.
        let long = "line\n".repeat(3_000);
        let child = run(&[(User, "everything"), (Assistant, &long)]);
        let mut call = call_for(&parent);
        let SettledStep::Store { turn, report, .. } = call.settle(&child) else {
            panic!("a long report goes to a file");
        };
        assert_eq!(report, long);
        assert!(call.report_stored(turn, "excerpt".into()));
        assert_eq!(call.settle(&child), noted("> everything", "excerpt"));
    }

    #[test]
    fn a_long_user_message_is_cut_in_the_note() {
        let quote = quoted_user_message(&"é".repeat(600));
        assert_eq!(quote, format!("> {}…", "é".repeat(500)));
        assert_eq!(quoted_user_message(" a\n\nb "), "> a\n> \n> b");
    }

    #[test]
    fn only_the_models_own_request_runs_before_the_report_is_handed_over() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut child = settled_child(&parent, "First answer.");
        let queue = |child: &mut AgentSession, text: &str| {
            child
                .queued_messages
                .push(ComposerSubmission::plain(text.into()).into_queued_message());
        };
        let mut call = call_for(&parent);
        queue(&mut child, "a question from the user");
        assert!(!call.take_up_queued_request(&mut child));
        assert_eq!(
            call.settle(&child),
            SettledStep::Ready(SubagentOutcome::Completed, "First answer.".into())
        );

        // The model's request goes first, and the report covers both runs.
        call.asked.push("check b.rs too".into());
        queue(&mut child, "check b.rs too");
        assert!(call.take_up_queued_request(&mut child));
        assert_eq!(child.queued_messages[0].content, "check b.rs too");
        assert_eq!(child.queued_messages.len(), 2);
        child.queued_messages.remove(0);
        child.begin_turn("check b.rs too");
        child.push_message(MessageRole::Assistant, "Second answer.");
        child.finish_active_turn(TurnStatus::Completed);
        assert!(!call.take_up_queued_request(&mut child));
        assert_eq!(
            call.settle(&child),
            SettledStep::Ready(
                SubagentOutcome::Completed,
                "First answer.\n\nSecond answer.".into()
            )
        );
    }

    #[test]
    fn a_late_request_holds_the_report_until_the_provider_answers() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
        let mut child = settled_child(&parent, "First answer.");
        let steer = |text: &str| ComposerSubmission::plain(text.into());
        let mut call = call_for(&parent);
        let mut steers = VecDeque::from([steer("a word from the user")]);
        // The user's own late message never delays the report.
        assert!(!call.awaits_late_request(&child, &steers));
        call.asked.push("check b.rs too".into());
        assert!(!call.awaits_late_request(&child, &steers));

        steers.push_back(steer("check b.rs too"));
        assert!(call.awaits_late_request(&child, &steers));
        // A child still at work, stopped or failed has nothing to wait for.
        child.status = SessionStatus::Working;
        assert!(!call.awaits_late_request(&child, &steers));
        child.status = SessionStatus::Idle;
        for status in [TurnStatus::Interrupted, TurnStatus::Failed] {
            child.turns.last_mut().unwrap().status = status;
            assert!(!call.awaits_late_request(&child, &steers));
        }
        child.turns.last_mut().unwrap().status = TurnStatus::Completed;

        // Turned down: it moves to the queue and runs before the report goes.
        let request = steers.pop_back().unwrap();
        child
            .queued_messages
            .insert(0, request.into_queued_message());
        assert!(!call.awaits_late_request(&child, &steers));
        assert!(call.take_up_queued_request(&mut child));
        // Taken up once, it is not waited for again.
        assert!(call.asked.is_empty());
    }

    #[test]
    fn a_withdrawn_steer_runs_next_only_for_a_subagent_that_finished_well() {
        let parent = settled_child(
            &AgentSession::new(Uuid::new_v4(), ProviderKind::Pi),
            "a task's reply",
        );
        let mut child = settled_child(&parent, "done");
        assert!(withdrawn_steer_runs_next(&child));
        // Stopped, or already busy with a newer turn.
        child.turns.last_mut().unwrap().status = TurnStatus::Interrupted;
        assert!(!withdrawn_steer_runs_next(&child));
        child.begin_turn("next");
        child.status = SessionStatus::Working;
        assert!(!withdrawn_steer_runs_next(&child));

        let mut task = parent;
        task.subagent = None;
        assert!(!withdrawn_steer_runs_next(&task));
    }

    #[test]
    fn a_report_over_two_runs_quotes_the_user_once_and_in_order() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        for long in [false, true] {
            let answers = if long {
                ["one\n".repeat(3_000), "two\n".repeat(3_000)]
            } else {
                ["one".to_owned(), "two".to_owned()]
            };
            let mut call = call_for(&parent);
            call.asked.push("check b.rs too".into());
            let mut child = child_of(&parent, "call-1");
            for (prompt, steer, answer) in [
                ("review", "skip a.rs", &answers[0]),
                ("check b.rs too", "be brief", &answers[1]),
            ] {
                child.begin_turn(prompt);
                child.push_message(MessageRole::User, steer);
                child.push_message(MessageRole::Assistant, answer);
                child.finish_active_turn(TurnStatus::Completed);
                if prompt == "review" {
                    child.queued_messages.push(
                        ComposerSubmission::plain("check b.rs too".into()).into_queued_message(),
                    );
                    assert!(call.take_up_queued_request(&mut child));
                    child.queued_messages.clear();
                }
            }
            let both = format!("{}\n\n{}", answers[0], answers[1]);
            let body = if long {
                let SettledStep::Store { turn, report, .. } = call.settle(&child) else {
                    panic!("a long report goes to a file");
                };
                // The file holds the subagent's words only.
                assert_eq!(report, both);
                assert!(call.report_stored(turn, "excerpt".into()));
                "excerpt".to_owned()
            } else {
                both
            };
            assert_eq!(
                call.settle(&child),
                SettledStep::Ready(
                    SubagentOutcome::Completed,
                    format!(
                        "While the subagent worked, the user told it:\n\n\
                         > skip a.rs\n\n> be brief\n\nIts report:\n\n{body}"
                    )
                )
            );
        }
    }

    #[test]
    fn a_request_never_stands_for_the_users_message_of_the_same_words() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut call = call_for(&parent);
        call.asked.push("continue".into());
        let mut child = child_of(&parent, "call-1");
        child.begin_turn("review");
        child.push_message(MessageRole::User, "continue");
        child.push_message(MessageRole::Assistant, "done");
        child.finish_active_turn(TurnStatus::Completed);

        // The request joined the run, so what is queued is the user's.
        child
            .queued_messages
            .push(ComposerSubmission::plain("continue".into()).into_queued_message());
        assert!(!call.take_up_queued_request(&mut child));
        assert_eq!(
            call.settle(&child),
            SettledStep::Ready(SubagentOutcome::Completed, "done".into())
        );

        // Both joined it: one of them is the user's.
        let turn = child.turns[0].id;
        child
            .messages
            .push(Message::new_for_turn(MessageRole::User, "continue", turn));
        assert_eq!(call.split_last_run(&child).0, ["> continue"]);
    }

    #[test]
    fn a_message_to_a_starting_subagent_joins_only_the_turn_being_started() {
        let parent = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut child = child_of(&parent, "call-1");
        child
            .queued_messages
            .push(ComposerSubmission::plain("skip a.rs".into()).into_queued_message());
        let turn = child.begin_turn("review");
        child.status = SessionStatus::Working;
        let early = EarlyMessage {
            child: child.id,
            turn,
            message: child.queued_messages[0].id,
        };

        assert_eq!(
            early_message_step(&child, early, false),
            EarlyMessageStep::Wait
        );
        child.mark_active_turn_provider_started();
        assert_eq!(
            early_message_step(&child, early, true),
            EarlyMessageStep::Steer
        );
        // A provider that cannot steer keeps it as a follow-up.
        assert_eq!(
            early_message_step(&child, early, false),
            EarlyMessageStep::LeaveQueued
        );

        // The user took it back.
        let queued = std::mem::take(&mut child.queued_messages);
        assert_eq!(
            early_message_step(&child, early, true),
            EarlyMessageStep::LeaveQueued
        );
        child.queued_messages = queued;

        // Stopped, or it never started: a later turn does not get it.
        child.finish_active_turn(TurnStatus::Interrupted);
        assert_eq!(
            early_message_step(&child, early, true),
            EarlyMessageStep::LeaveQueued
        );
        child.begin_turn("something else");
        child.mark_active_turn_provider_started();
        assert_eq!(
            early_message_step(&child, early, true),
            EarlyMessageStep::LeaveQueued
        );
    }

    #[test]
    fn only_antigravity_has_a_foreground_subagent_promotion_limit() {
        assert_eq!(
            foreground_subagent_limit(ProviderKind::Antigravity),
            Some(AGY_SUBAGENT_FOREGROUND_LIMIT)
        );
        assert!(AGY_SUBAGENT_FOREGROUND_LIMIT < Duration::from_secs(180));
        assert_eq!(foreground_subagent_limit(ProviderKind::Claude), None);
        assert_eq!(foreground_subagent_limit(ProviderKind::Codex), None);
        assert_eq!(foreground_subagent_limit(ProviderKind::Pi), None);
    }
}
