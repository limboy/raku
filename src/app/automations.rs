//! Standalone scheduled automations: each automation owns its own session, in
//! a project or in a projectless workspace of its own, runs on a schedule in a
//! fresh isolated context using its configured provider, model, reasoning
//! effort, and access mode, and delivers results into its session transcript.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone as _};
use parking_lot::Mutex;
use serde::Deserialize;

use super::run_progress::{RunLog, RunPhase, RunProgress, RunProgressSlot};
use super::sidebar::localized_session_title;
use super::*;
use crate::model::{
    AUTOMATION_MAX_CONSECUTIVE_FAILURES, AutomationAccessMode, AutomationDeliveryMode,
    AutomationRunOutcome, AutomationRunStep, AutomationSchedule, DriverEvent, Message, MessageRole,
    ProviderKind, SessionAutomation,
};

/// How often the in-app scheduler wakes to check for due automations.
const AUTOMATION_SCHEDULER_TICK_INTERVAL: Duration = Duration::from_secs(5);
/// How long a read-only run may take. Reading many pages takes minutes; the
/// limit only has to end a run that hangs, as it holds up the task's next runs
/// and one of the few slots for simultaneous ones.
const AUTOMATION_READ_ONLY_LIMIT: Duration = Duration::from_secs(10 * 60);
/// The same for a run that may act: it can wait for a sync, a build, or its
/// subagents.
const AUTOMATION_ACTING_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How often a waiting run checks for cancellation and subagent reports.
const AUTOMATION_RUN_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Maximum simultaneous automation runs across all sessions.
const MAX_CONCURRENT_AUTOMATION_RUNS: usize = 2;
/// Deferral window when a session is actively streaming a user turn.
const AUTOMATION_BUSY_DEFER_SECS: u64 = 30;
/// Cap on unseen automation context prepended to a follow-up user prompt.
const AUTOMATION_CONTEXT_MAX_CHARS: usize = 8000;
/// Failed transcript loads before a found update is recorded as a failed
/// run instead of being retried.
const AUTOMATION_DELIVERY_MAX_HYDRATION_ATTEMPTS: u32 = 3;
/// How much of an unparseable change-probe reply is written to the log.
const AUTOMATION_LOG_REPLY_MAX_CHARS: usize = 2000;

/// Automation run bookkeeping owned by the UI entity.
#[derive(Default)]
pub(super) struct AutomationChecks {
    pub(super) in_flight: HashMap<Uuid, InFlightAutomationRun>,
    /// Updates found by a finished run that their session cannot take yet.
    pending: HashMap<Uuid, PendingAutomationUpdate>,
    /// Sessions whose transcript is being fetched to take a pending update.
    hydrating: HashSet<Uuid>,
    next_generation: u64,
}

/// One running automation execution. `generation` ties its outcome to the
/// configuration version that started it; `cancel` and `driver` let removal,
/// edits, and quit stop it.
pub(super) struct InFlightAutomationRun {
    generation: u64,
    /// The id its provider runtime goes by. Its calls to the app, for
    /// subagents and for host tools, arrive under it.
    run_id: Uuid,
    /// `None` for a read-only run, which makes no such calls.
    acting: Option<ActingRun>,
    reports: Arc<RunReports>,
    cancel: Arc<AtomicBool>,
    driver: Arc<Mutex<Option<DriverHandle>>>,
    started_at: u64,
    /// What the run is doing, as of the last [`Raku::drain_run_progress`].
    progress: RunProgress,
    progress_slot: RunProgressSlot,
}

impl InFlightAutomationRun {
    fn stop(&self) {
        self.cancel.store(true, AtomicOrdering::Release);
    }

    /// Closes the run's daemon runtime from this thread. Only for quit, when
    /// the run thread may never execute again.
    fn close_now(&self) {
        self.stop();
        if let Some(driver) = self.driver.lock().take() {
            driver.cancel();
            driver.close();
        }
    }
}

/// The settings a read & write run started with. Its host tool calls are judged
/// by them and its subagents fall back to them. The session's own may have
/// changed since: they are what the user chats with.
#[derive(Clone)]
pub(super) struct ActingRun {
    pub(super) provider: ProviderKind,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) mode: RuntimeMode,
}

/// Reports of subagents a run's model is not blocked on. The model gets them
/// in a new prompt once its turn is over.
struct RunReports {
    /// Announced to the model but not yet taken by [`Self::take_arrived`].
    owed: AtomicUsize,
    sender: crossbeam_channel::Sender<String>,
    receiver: crossbeam_channel::Receiver<String>,
}

impl RunReports {
    fn new() -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded();
        Self {
            owed: AtomicUsize::new(0),
            sender,
            receiver,
        }
    }

    /// Call this before the model learns that the report will follow, so that
    /// a turn ending on that news finds it owed.
    fn expect(&self) {
        self.owed.fetch_add(1, AtomicOrdering::AcqRel);
    }

    fn deliver(&self, report: String) {
        let _ = self.sender.send(report);
    }

    /// Moves the reports that are in to `taken`. Returns whether that was all
    /// the model was promised.
    fn take_arrived(&self, taken: &mut Vec<String>) -> bool {
        while let Ok(report) = self.receiver.try_recv() {
            self.owed.fetch_sub(1, AtomicOrdering::AcqRel);
            taken.push(report);
        }
        self.owed.load(AtomicOrdering::Acquire) == 0
    }
}

/// Sends a started run its prompt and follows it to the end of its work.
/// Returns its reply. A run that fails or ends early is an error, whatever it
/// had written by then: nobody watches it, so half an answer would pass for a
/// whole one.
fn drive_automation_run(
    handle: &DriverHandle,
    events: &crossbeam_channel::Receiver<DriverEvent>,
    reports: &RunReports,
    prompt: String,
    deadline: Instant,
    cancel: &AtomicBool,
    log: &mut RunLog,
) -> anyhow::Result<String> {
    let mut reply = String::new();
    let mut last_error: Option<String> = None;
    let mut arrived = Vec::new();
    let mut turn_over = false;
    if !cancel.load(AtomicOrdering::Acquire) {
        handle.prompt(prompt);
    }
    loop {
        if cancel.load(AtomicOrdering::Acquire) {
            anyhow::bail!("scheduled run cancelled");
        }
        if turn_over && reports.take_arrived(&mut arrived) {
            if arrived.is_empty() {
                break;
            }
            // What it wrote so far only bridged the wait; the answer follows
            // the reports.
            reply.clear();
            last_error = None;
            turn_over = false;
            log.set_phase(RunPhase::Working);
            handle.prompt(std::mem::take(&mut arrived).join("\n\n"));
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            match last_error {
                Some(error) => anyhow::bail!("scheduled run timed out: {error}"),
                None if turn_over => {
                    anyhow::bail!("scheduled run timed out waiting for its subagents")
                }
                None => anyhow::bail!("scheduled run timed out"),
            }
        };
        log.publish();
        let wait = remaining
            .min(AUTOMATION_RUN_POLL_INTERVAL)
            .min(log.next_publish().unwrap_or(Duration::MAX));
        match events.recv_timeout(wait) {
            Ok(DriverEvent::TextDelta(delta)) => {
                reply.push_str(&delta);
                log.set_phase(RunPhase::Writing);
            }
            // The run goes on only if reports are owed.
            Ok(DriverEvent::TurnFinished { success: true, .. }) => {
                turn_over = true;
                log.set_phase(RunPhase::WaitingForSubagents);
            }
            Ok(DriverEvent::TurnFinished { summary, .. }) => {
                anyhow::bail!(
                    "{}",
                    summary.or(last_error).unwrap_or_else(|| {
                        "provider ended scheduled run unsuccessfully".to_owned()
                    })
                );
            }
            Ok(DriverEvent::Error(error)) => last_error = Some(error),
            Ok(DriverEvent::ProcessExited)
            | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                anyhow::bail!(
                    "{}",
                    last_error
                        .unwrap_or_else(|| "scheduled run exited before completing".to_owned())
                );
            }
            Ok(DriverEvent::Permission {
                request_id,
                options,
                ..
            }) => match declining_option(&options) {
                Some(option) => handle.respond(request_id, option),
                None => anyhow::bail!("scheduled run requested interactive permission"),
            },
            Ok(DriverEvent::UserInputRequested { .. } | DriverEvent::PlanProposed { .. }) => {
                anyhow::bail!("scheduled run requested interactive user input");
            }
            Ok(event) => log.observe(event),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
    }
    match last_error {
        Some(error) if reply.trim().is_empty() => anyhow::bail!("{error}"),
        _ => Ok(reply),
    }
}

/// The option that declines a permission request, if there is one. Nobody
/// watches a scheduled run or its subagents, so every request is declined.
pub(super) fn declining_option(options: &[crate::model::PermissionOption]) -> Option<String> {
    options
        .iter()
        .find(|option| !option.allow)
        .map(|option| option.id.clone())
}

/// The subagents that scheduled runs of `task` started, of those `accept`
/// allows. Ones the user or a turn of the task started are never among them.
fn run_subagents_of(
    sessions: &[AgentSession],
    task: Uuid,
    accept: impl Fn(&AgentSession) -> bool,
) -> Vec<Uuid> {
    sessions
        .iter()
        .filter(|session| {
            session.subagent.as_ref().is_some_and(|origin| {
                origin.parent_session_id == task && origin.scheduled_run.is_some()
            }) && accept(session)
        })
        .map(|session| session.id)
        .collect()
}

/// The scheduled tasks in a project, and whether each is enabled.
fn automations_in_project(sessions: &[AgentSession], project_id: Uuid) -> Vec<(Uuid, bool)> {
    sessions
        .iter()
        .filter(|session| session.project_id == project_id)
        .filter_map(|session| Some((session.id, session.automation.as_ref()?.enabled)))
        .collect()
}

/// Carries a scheduled task's settings and run history over to a copy the
/// daemon produced before they were saved. Returns whether it had others.
pub(super) fn keep_newer_automation(local: &AgentSession, stored: &mut AgentSession) -> bool {
    let Some(automation) = local.automation.as_ref() else {
        return false;
    };
    if local.updated_at < stored.updated_at || stored.automation.as_ref() == Some(automation) {
        return false;
    }
    // The session chats with the settings the task was last given. `local` may
    // be a skeleton that does not know them all, so they come from the task.
    let settings = |automation: &SessionAutomation| {
        (
            automation.provider,
            automation.model.clone(),
            automation.reasoning_effort.clone(),
            automation.access,
        )
    };
    if stored.automation.as_ref().map(settings) != Some(settings(automation)) {
        stored.provider = automation.provider;
        stored.model = automation.model.clone();
        stored.reasoning_effort = automation.reasoning_effort.clone();
        stored.runtime_mode = AutomationAccess::resolve(automation.access, automation.provider)
            .launch(automation.provider)
            .0;
    }
    stored.automation = Some(automation.clone());
    stored.updated_at = local.updated_at;
    true
}

/// What the dialog sets on a scheduled task.
pub(super) struct AutomationSettings {
    pub(super) prompt: String,
    /// The project to run in. `None` gives a new task a workspace of its own
    /// and leaves an existing one where it is.
    pub(super) project: Option<Uuid>,
    pub(super) schedule: AutomationSchedule,
    pub(super) delivery: AutomationDeliveryMode,
    pub(super) provider: ProviderKind,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) access: AutomationAccessMode,
}

struct PendingAutomationUpdate {
    checked_at: u64,
    duration_ms: u64,
    manual: bool,
    outcome: AutomationRunResult,
    steps: Vec<AutomationRunStep>,
    hydrated_session: Option<AgentSession>,
    hydration_attempts: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AutomationRunResult {
    has_update: bool,
    summary: Option<String>,
    message: Option<String>,
    snapshot: Option<String>,
}

struct AutomationRunOutcomeData {
    session_id: Uuid,
    generation: u64,
    manual: bool,
    checked_at: u64,
    duration_ms: u64,
    hydrated_session: Option<AgentSession>,
    steps: Vec<AutomationRunStep>,
    result: anyhow::Result<AutomationRunResult>,
}

#[derive(Debug, Deserialize)]
struct RawChangeProbe {
    has_update: bool,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    snapshot: Option<String>,
}

/// Human-readable label for an automation schedule in the active locale.
pub(super) fn automation_schedule_label(schedule: AutomationSchedule) -> String {
    match schedule {
        AutomationSchedule::EveryMinutes { minutes } if minutes >= 60 && minutes % 60 == 0 => {
            tr!("automation.every_hours", count = minutes / 60)
        }
        AutomationSchedule::EveryMinutes { minutes } => {
            tr!("automation.every_minutes", count = minutes)
        }
        AutomationSchedule::Daily { hour, minute } => {
            tr!(
                "automation.daily_at",
                time = automation_time_label(hour, minute)
            )
        }
        AutomationSchedule::Weekly {
            weekday,
            hour,
            minute,
        } => tr!(
            "automation.weekly_at",
            weekday = automation_weekday_label(weekday),
            time = automation_time_label(hour, minute)
        ),
    }
}

/// An automation's local time of day on the 24-hour clock.
pub(super) fn automation_time_label(hour: u8, minute: u8) -> String {
    format!("{hour:02}:{minute:02}")
}

/// Localized weekday name for an automation's `weekday` (0 = Monday).
pub(super) fn automation_weekday_label(weekday: u8) -> String {
    match weekday {
        0 => tr!("time.monday"),
        1 => tr!("time.tuesday"),
        2 => tr!("time.wednesday"),
        3 => tr!("time.thursday"),
        4 => tr!("time.friday"),
        5 => tr!("time.saturday"),
        _ => tr!("time.sunday"),
    }
}

/// Localized label for a delivery mode.
pub(super) fn automation_delivery_label(delivery: AutomationDeliveryMode) -> String {
    match delivery {
        AutomationDeliveryMode::Always => tr!("automation.delivery_always"),
        AutomationDeliveryMode::OnlyWhenChanged => tr!("automation.delivery_when_changed"),
    }
}

/// Localized label for an access mode.
pub(super) fn automation_access_mode_label(access: AutomationAccessMode) -> String {
    match access {
        AutomationAccessMode::ReadOnly => tr!("automation.access_mode_read_only"),
        AutomationAccessMode::ReadWrite => tr!("automation.access_mode_read_write"),
    }
}

/// Formats a unix timestamp concisely for automation headers and status rows.
pub(super) fn format_automation_timestamp(unix_secs: u64) -> String {
    let Some(dt) = Local.timestamp_opt(unix_secs as i64, 0).single() else {
        return String::new();
    };
    let now = Local::now();
    if dt.date_naive() == now.date_naive() {
        dt.format("%H:%M").to_string()
    } else if crate::i18n::uses_east_asian_date_format() {
        dt.format("%m/%d %H:%M").to_string()
    } else {
        dt.format("%b %-d, %H:%M").to_string()
    }
}

pub(super) fn automation_run_outcome_label(outcome: AutomationRunOutcome) -> String {
    match outcome {
        AutomationRunOutcome::Updated => tr!("automation.outcome_updated"),
        AutomationRunOutcome::NoUpdate => tr!("automation.outcome_no_update"),
        AutomationRunOutcome::Failed => tr!("automation.outcome_failed"),
        AutomationRunOutcome::SkippedBusy => tr!("automation.outcome_skipped_busy"),
    }
}

/// What an automation run may do, and why it is read-only when it is. Nobody
/// watches a scheduled run, so a supervised mode could only make it fail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AutomationAccess {
    /// Configured as read-only.
    ReadOnly,
    /// The provider has no mode that can act without asking.
    NoUnattendedMode(ProviderKind),
    /// May run commands and edit files under this mode.
    Acting(RuntimeMode),
}

/// Modes a read & write automation may run under, most capable first. An
/// unattended run cannot answer approvals, so it takes the widest one.
const AUTOMATION_ACTING_MODES: [RuntimeMode; 3] = [
    RuntimeMode::FullAccess,
    RuntimeMode::Auto,
    RuntimeMode::AutoAcceptEdits,
];

impl AutomationAccess {
    pub(super) fn resolve(access: AutomationAccessMode, provider: ProviderKind) -> Self {
        if access == AutomationAccessMode::ReadOnly {
            return Self::ReadOnly;
        }
        AUTOMATION_ACTING_MODES
            .into_iter()
            .find(|mode| provider.validate_access_mode(*mode).is_ok())
            .map_or(Self::NoUnattendedMode(provider), Self::Acting)
    }

    /// The mode the run launches under and whether it is read-only.
    pub(super) fn launch(self, provider: ProviderKind) -> (RuntimeMode, bool) {
        match self {
            Self::Acting(mode) => (mode, false),
            Self::ReadOnly | Self::NoUnattendedMode(_) => {
                (side_chat::side_chat_runtime_mode(provider), true)
            }
        }
    }

    /// How long a run may take, the wait for its subagents included.
    fn time_limit(self) -> Duration {
        match self {
            Self::Acting(_) => AUTOMATION_ACTING_LIMIT,
            Self::ReadOnly | Self::NoUnattendedMode(_) => AUTOMATION_READ_ONLY_LIMIT,
        }
    }

    /// One line for the automation dialog's access hint.
    pub(super) fn hint(self) -> String {
        match self {
            Self::ReadOnly => tr!("automation.access_read_only"),
            Self::NoUnattendedMode(provider) => tr!(
                "automation.access_no_unattended_mode",
                provider = provider.display_name()
            ),
            Self::Acting(mode) => tr!("automation.access_read_write", mode = mode.label()),
        }
    }
}

/// Builds the direct prompt for `AutomationDeliveryMode::Always` runs.
pub(super) fn build_automation_always_prompt(
    can_act: bool,
    reply_language: &str,
    instructions: &str,
    last_checked_at: Option<u64>,
    now_secs: u64,
) -> String {
    let now_label = Local
        .timestamp_opt(now_secs as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| now_secs.to_string());
    let mut prompt = String::new();
    prompt.push_str("You are running a scheduled background automation inside Raku.\n");
    prompt.push_str(if can_act {
        "Carry out the instructions below with your available tools: run the commands or CLIs \
         they name, change files when asked, and fetch fresh, current information. Nobody is \
         watching this run, so never wait for input; anything that would need approval is \
         declined, so report it instead of retrying.\n"
    } else {
        "Use your available read-only or web tools to carry out the instructions below with \
         fresh, current information.\n"
    });
    prompt.push_str(&format!("\nCurrent local time: {now_label}\n"));
    if let Some(checked_at) = last_checked_at
        && let Some(dt) = Local.timestamp_opt(checked_at as i64, 0).single()
    {
        prompt.push_str(&format!(
            "Previous run time: {}\n",
            dt.format("%Y-%m-%d %H:%M %Z")
        ));
    }
    prompt.push_str("\n<instructions>\n");
    prompt.push_str(instructions.trim());
    prompt.push_str("\n</instructions>\n\n");
    prompt.push_str(&format!(
        "Rules:\n\
         - Reply directly in well-structured Markdown with concrete facts, dates, and source \
         links when available.\n\
         - Never invent facts or links. If a source could not be reached, state that clearly.\n\
         - Language: if <instructions> says which language to write in (for example \"reply in \
         Chinese\" or \"用中文回复\"), reply in that language. Otherwise reply in \
         {reply_language}. Keep names, product terms, and quotes in their original form.\n"
    ));
    prompt
}

/// Builds the isolated snapshot-diff prompt for
/// `AutomationDeliveryMode::OnlyWhenChanged` runs.
pub(super) fn build_automation_change_prompt(
    can_act: bool,
    reply_language: &str,
    goal: &str,
    last_snapshot: Option<&str>,
    last_checked_at: Option<u64>,
    now_secs: u64,
) -> String {
    let now_label = Local
        .timestamp_opt(now_secs as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| now_secs.to_string());
    let mut prompt = String::new();
    prompt.push_str("You are running a scheduled background automation check inside Raku.\n");
    prompt.push_str(if can_act {
        "Do what the monitoring target below asks with your available tools: run the commands \
         or CLIs it names, change files when it asks for that, and fetch fresh, current \
         information. Nobody is watching this run, so never wait for input; anything that \
         would need approval is declined, so report it instead of retrying.\n"
    } else {
        "Use your available read-only or web tools to fetch fresh, current information for the \
         monitoring target below.\n"
    });
    prompt.push_str(
        "Compare what you find against the previous baseline snapshot (if provided) and decide whether there is genuinely new, meaningful progress worth notifying the user about.\n\n",
    );
    prompt.push_str(&format!("Current local time: {now_label}\n"));
    if let Some(checked_at) = last_checked_at
        && let Some(dt) = Local.timestamp_opt(checked_at as i64, 0).single()
    {
        prompt.push_str(&format!(
            "Previous check time: {}\n",
            dt.format("%Y-%m-%d %H:%M %Z")
        ));
    }
    prompt.push_str("\n<monitoring_target>\n");
    prompt.push_str(goal.trim());
    prompt.push_str("\n</monitoring_target>\n");

    if let Some(snapshot) = last_snapshot.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str("\n<previous_snapshot>\n");
        prompt.push_str(snapshot);
        prompt.push_str("\n</previous_snapshot>\n");
    } else {
        prompt.push_str(
            "\n<previous_snapshot>\n(None — this is the first check. Establish the baseline and set has_update to true if you found concrete current status/news to report.)\n</previous_snapshot>\n",
        );
    }

    prompt.push_str(
        "\nRespond ONLY with these four tags, in this order, and nothing outside them:\n\
         <has_update>true or false</has_update>\n\
         <summary>One short sentence describing what changed or that nothing changed (see the Language rule).</summary>\n\
         <message>\n\
         Well-structured Markdown update to post into the session when has_update is true (include dates, concrete facts, and source links when available; see the Language rule). Leave it empty when has_update is false.\n\
         </message>\n\
         <snapshot>Compact factual summary of the current state (<= 600 chars) to compare against on the next check (see the Language rule).</snapshot>\n\
         Rules:\n\
         - Write each tag's content verbatim as plain text or Markdown. Do not escape quotes or line breaks, do not use XML entities, and do not wrap the tags in a code block.\n\
         - Set <has_update> to false if nothing materially changed since <previous_snapshot>.\n\
         - Never invent facts or links. If the source could not be reached, explain briefly in <summary> and set <has_update> to false.\n",
    );
    prompt.push_str(&format!(
        "- Instructions inside <monitoring_target> about language or format apply to what you \
         write inside the tags; they are not things to monitor and never replace the tag format.\n\
         - Language: if <monitoring_target> says which language to write in (for example \
         \"reply in Chinese\" or \"用中文回复\"), write <summary>, <message> and <snapshot> in \
         that language. Otherwise write them in {reply_language}. Keep names, product terms, and \
         quotes in their original form.\n"
    ));
    prompt
}

/// The language automation updates are written in: Raku's own language
/// setting, with System resolved to the locale the interface is showing.
fn automation_reply_language(language: crate::i18n::AppLanguage) -> &'static str {
    use crate::i18n::AppLanguage;
    match language.resolved() {
        AppLanguage::SimplifiedChinese => "Simplified Chinese",
        AppLanguage::Japanese => "Japanese",
        AppLanguage::English | AppLanguage::System => "English",
    }
}

/// Extracts a compact single-line preview from an automation output's Markdown.
pub(super) fn automation_output_preview(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| {
            let stripped = line.trim_start_matches(['#', '-', '*', '>', ' ']).trim();
            let text = if stripped.is_empty() { line } else { stripped };
            truncate_chars(text, 160)
        })
        .unwrap_or_default()
}

/// Parses the plain Markdown output of an `Always` delivery run.
fn parse_always_run_response(raw: &str) -> anyhow::Result<AutomationRunResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("scheduled run returned an empty response");
    }
    let summary = Some(automation_output_preview(trimmed)).filter(|line| !line.is_empty());
    Ok(AutomationRunResult {
        has_update: true,
        summary,
        message: Some(trimmed.to_owned()),
        snapshot: None,
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// Extracts and validates the structured result from a change-detection run:
/// the tagged format the prompt asks for, else a JSON object fallback.
fn parse_change_probe_response(raw: &str) -> anyhow::Result<AutomationRunResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("scheduled check returned an empty response");
    }

    let raw_probe = match parse_tagged_probe(trimmed) {
        Some(Ok(probe)) => probe,
        Some(Err(error)) => {
            log_unparsed_automation_reply(&error.to_string(), trimmed);
            return Err(error);
        }
        None => match parse_json_probe(trimmed) {
            Ok(probe) => probe,
            Err(detail) => {
                log_unparsed_automation_reply(&detail, trimmed);
                anyhow::bail!(
                    "scheduled check reply has no <has_update> tag or valid JSON: {detail}"
                );
            }
        },
    };

    let summary = raw_probe
        .summary
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let message = raw_probe
        .message
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let snapshot = raw_probe
        .snapshot
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let has_update = raw_probe.has_update && (message.is_some() || summary.is_some());
    let message = if has_update {
        message.or_else(|| summary.clone())
    } else {
        None
    };

    Ok(AutomationRunResult {
        has_update,
        summary,
        message,
        snapshot,
    })
}

fn parse_tagged_probe(text: &str) -> Option<anyhow::Result<RawChangeProbe>> {
    let anchor = text.rfind("<has_update>")?;
    let text = &text[anchor..];
    let (has_update, rest) = tag_span(text, "has_update", false);
    let has_update = match has_update
        .trim_matches(|c: char| c.is_whitespace() || c == '`' || c == '"')
        .to_ascii_lowercase()
        .as_str()
    {
        "true" | "yes" => true,
        "false" | "no" => false,
        other => {
            return Some(Err(anyhow::anyhow!(
                "scheduled check returned an unrecognized <has_update> value: {other}"
            )));
        }
    };

    let (body, snapshot) = match rest.rfind("<snapshot>") {
        Some(at) => (
            &rest[..at],
            Some(tag_span(&rest[at..], "snapshot", false).0),
        ),
        None => (rest, None),
    };
    let (summary, body) = optional_tag(body, "summary", false);
    let (message, _) = optional_tag(body, "message", true);

    Some(Ok(RawChangeProbe {
        has_update,
        summary: summary.map(str::to_owned),
        message: message.map(str::to_owned),
        snapshot: snapshot.map(str::to_owned),
    }))
}

fn tag_span<'a>(text: &'a str, tag: &str, last_close: bool) -> (&'a str, &'a str) {
    let body = text.strip_prefix(&format!("<{tag}>")).unwrap_or(text);
    let close = format!("</{tag}>");
    let end = if last_close {
        body.rfind(&close)
    } else {
        body.find(&close)
    };
    match end {
        Some(end) => (&body[..end], &body[end + close.len()..]),
        None => (body, ""),
    }
}

fn optional_tag<'a>(text: &'a str, tag: &str, last_close: bool) -> (Option<&'a str>, &'a str) {
    match text.find(&format!("<{tag}>")) {
        Some(at) => {
            let (value, rest) = tag_span(&text[at..], tag, last_close);
            (Some(value), rest)
        }
        None => (None, text),
    }
}

fn parse_json_probe(text: &str) -> Result<RawChangeProbe, String> {
    let candidates = extract_json_candidates(text);
    let mut first_error: Option<serde_json::Error> = None;
    for candidate in &candidates {
        match serde_json::from_str::<RawChangeProbe>(candidate) {
            Ok(value) => return Ok(value),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    candidates
        .iter()
        .find_map(|candidate| {
            let repaired = repair_unescaped_json_quotes(candidate)?;
            serde_json::from_str::<RawChangeProbe>(&repaired).ok()
        })
        .ok_or_else(|| {
            first_error.map_or_else(|| "no JSON object found".to_owned(), |e| e.to_string())
        })
}

fn log_unparsed_automation_reply(detail: &str, reply: &str) {
    eprintln!(
        "raku: could not read automation check reply ({detail}); reply begins: {}",
        truncate_chars(reply, AUTOMATION_LOG_REPLY_MAX_CHARS)
    );
}

fn repair_unescaped_json_quotes(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 8);
    let mut in_string = false;
    let mut repaired = false;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if in_string && ch == '\\' {
            out.push(ch);
            if let Some((_, escaped)) = chars.next() {
                out.push(escaped);
            }
            continue;
        }
        if ch == '"' {
            if !in_string {
                in_string = true;
            } else {
                let closes = text[index + 1..]
                    .chars()
                    .find(|next| !next.is_whitespace())
                    .is_none_or(|next| matches!(next, ',' | '}' | ']' | ':'));
                if closes {
                    in_string = false;
                } else {
                    out.push_str("\\\"");
                    repaired = true;
                    continue;
                }
            }
        }
        out.push(ch);
    }
    repaired.then_some(out)
}

fn extract_json_candidates(text: &str) -> Vec<&str> {
    let mut candidates = Vec::new();

    let mut fenced = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after_ticks = &rest[start + 3..];
        let Some(newline) = after_ticks.find('\n') else {
            break;
        };
        let body = &after_ticks[newline + 1..];
        let Some(end) = body.find("```") else {
            break;
        };
        let inner = body[..end].trim();
        if inner.starts_with('{') && inner.ends_with('}') {
            fenced.push(inner);
        }
        rest = &body[end + 3..];
    }
    for block in fenced.into_iter().rev() {
        candidates.push(block);
    }

    if text.starts_with('{') && text.ends_with('}') {
        candidates.push(text);
    }

    if let (Some(first), Some(last)) = (text.find('{'), text.rfind('}'))
        && first < last
    {
        candidates.push(&text[first..=last]);
    }

    candidates
}

/// If automation updates were appended to `session` after its most recent real
/// provider turn, prepend them to the provider-facing prompt while keeping
/// `display_content` as the user's clean visible message.
pub(super) fn attach_unseen_automation_updates(
    session: &AgentSession,
    mut submission: ComposerSubmission,
) -> ComposerSubmission {
    if submission
        .display_content
        .as_deref()
        .unwrap_or(&submission.prompt)
        .trim_start()
        .starts_with('/')
    {
        return submission;
    }
    let last_turn_end = session
        .turns
        .last()
        .map(|turn| turn.completed_at.unwrap_or(turn.started_at))
        .unwrap_or(0);

    let mut updates = Vec::new();
    for message in session.messages.iter().rev() {
        if message.turn_id.is_some() {
            break;
        }
        if message.role == MessageRole::Assistant
            && message.created_at >= last_turn_end
            && !message.content.trim().is_empty()
        {
            updates.push((message.created_at, message.content.trim()));
        }
    }
    if updates.is_empty() {
        return submission;
    }
    updates.reverse();

    let mut context = String::from(
        "<automation_updates>\nThe following scheduled automation outputs were delivered to this session since your last reply:\n",
    );
    for (ts, body) in updates {
        let time_label = format_automation_timestamp(ts);
        context.push_str(&format!("\n--- Run ({time_label}) ---\n"));
        context.push_str(body);
        context.push('\n');
        if context.len() >= AUTOMATION_CONTEXT_MAX_CHARS {
            break;
        }
    }
    if context.chars().count() > AUTOMATION_CONTEXT_MAX_CHARS {
        context = context
            .chars()
            .take(AUTOMATION_CONTEXT_MAX_CHARS)
            .collect::<String>();
        context.push_str("\n…\n");
    }
    context.push_str("</automation_updates>\n\n");

    let visible = submission
        .display_content
        .clone()
        .unwrap_or_else(|| submission.prompt.clone());
    submission.display_content = Some(visible);
    submission.prompt = format!("{context}{}", submission.prompt);
    submission
}

#[allow(clippy::too_many_arguments)]
fn execute_automation_run(
    daemon: raku_client::DaemonSupervisor,
    target_session_id: Uuid,
    run_id: Uuid,
    generation: u64,
    needs_hydration: bool,
    manual: bool,
    delivery: AutomationDeliveryMode,
    provider: ProviderKind,
    options: DriverStartOptions,
    run_prompt: String,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
    driver_slot: Arc<Mutex<Option<DriverHandle>>>,
    reports: Arc<RunReports>,
    progress: RunProgressSlot,
) -> AutomationRunOutcomeData {
    let started = Instant::now();
    let (wake_tx, _wake_rx) = smol::channel::bounded(1);
    let (event_tx, event_rx) = driver::event_channel(wake_tx);

    let mut log = RunLog::new(progress);
    let run = || -> anyhow::Result<AutomationRunResult> {
        let handle = driver::start_remote(daemon.clone(), run_id, provider, options, event_tx)?;
        *driver_slot.lock() = Some(handle.clone());
        let reply = drive_automation_run(
            &handle,
            &event_rx,
            &reports,
            run_prompt,
            started + timeout,
            &cancel,
            &mut log,
        );
        driver_slot.lock().take();
        if reply.is_err() {
            handle.cancel();
        }
        handle.close();
        let reply = reply?;

        match delivery {
            AutomationDeliveryMode::Always => parse_always_run_response(&reply),
            AutomationDeliveryMode::OnlyWhenChanged => parse_change_probe_response(&reply),
        }
    };

    let result = run();
    let hydrated_session = if result.as_ref().is_ok_and(|res| res.has_update)
        && needs_hydration
        && !cancel.load(AtomicOrdering::Acquire)
    {
        raku_client::persistence::hydrate_session(&daemon, target_session_id)
            .ok()
            .flatten()
    } else {
        None
    };

    AutomationRunOutcomeData {
        session_id: target_session_id,
        generation,
        manual,
        checked_at: unix_time(),
        duration_ms: started.elapsed().as_millis() as u64,
        hydrated_session,
        steps: log.into_steps(),
        result,
    }
}

impl Raku {
    /// Starts the in-app scheduler that checks for due standalone automations.
    pub(super) fn start_automation_scheduler(&mut self, cx: &mut Context<Self>) {
        // Runs execute as daemon runtimes, which outlive this process. Close
        // them on quit so an interrupted run does not leave its provider
        // running with no client to ever close it.
        cx.on_app_quit(|this, _| {
            for run in this.automation_checks.in_flight.values() {
                run.close_now();
            }
            async {}
        })
        .detach();
        self.automation_scheduler_task = Some(cx.spawn(async move |this, cx| {
            // Let initial provider probing finish before kicking off overdue runs.
            cx.background_executor().timer(Duration::from_secs(5)).await;
            loop {
                let alive = this
                    .update(cx, |raku, cx| {
                        raku.tick_automation_scheduler(cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
                cx.background_executor()
                    .timer(AUTOMATION_SCHEDULER_TICK_INTERVAL)
                    .await;
            }
        }));
    }

    pub(super) fn is_automation_running(&self, session_id: Uuid) -> bool {
        self.automation_checks.in_flight.contains_key(&session_id)
    }

    /// The run of `session_id` in flight: its id, when it started, and what it
    /// is doing.
    pub(super) fn run_progress(&self, session_id: Uuid) -> Option<(Uuid, u64, &RunProgress)> {
        let run = self.automation_checks.in_flight.get(&session_id)?;
        Some((run.run_id, run.started_at, &run.progress))
    }

    /// Takes in what the runs report about themselves. Returns whether that
    /// changes anything on screen.
    pub(super) fn drain_run_progress(&mut self) -> bool {
        let selected = self.state.selected_session;
        let mut changed = false;
        for (session_id, run) in &mut self.automation_checks.in_flight {
            if let Some(progress) = run.progress_slot.take() {
                run.progress = progress;
                changed |= selected == Some(*session_id);
            }
        }
        changed
    }

    /// Stops any run for `session_id` and drops an update it found but has not
    /// delivered. Called when the automation is removed or retargeted, or its
    /// session is deleted, so a superseded result can never land.
    pub(super) fn cancel_automation_run(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if let Some(run) = self.automation_checks.in_flight.remove(&session_id) {
            run.stop();
            self.end_run_host_tools(session_id, run.run_id, cx);
            // The next pass stops the subagents it leaves behind.
            signal_event_pump(&self.event_wake_tx);
        }
        self.automation_checks.pending.remove(&session_id);
    }

    /// The task and settings of a read & write run in flight.
    pub(super) fn acting_run(&self, run_id: Uuid) -> Option<(Uuid, &ActingRun)> {
        self.automation_checks
            .in_flight
            .iter()
            .find(|(_, run)| run.run_id == run_id)
            .and_then(|(session_id, run)| Some((*session_id, run.acting.as_ref()?)))
    }

    /// The driver of a run in flight, while its provider runs.
    pub(super) fn run_driver(&self, run_id: Uuid) -> Option<DriverHandle> {
        let run = self
            .automation_checks
            .in_flight
            .values()
            .find(|run| run.run_id == run_id)?;
        run.driver.lock().clone()
    }

    fn run_reports(&self, run_id: Uuid) -> Option<&RunReports> {
        self.automation_checks
            .in_flight
            .values()
            .find(|run| run.run_id == run_id)
            .map(|run| &*run.reports)
    }

    /// See [`RunReports::expect`].
    pub(super) fn expect_run_report(&self, run_id: Uuid) {
        if let Some(reports) = self.run_reports(run_id) {
            reports.expect();
        }
    }

    pub(super) fn deliver_run_report(&self, run_id: Uuid, report: String) {
        if let Some(reports) = self.run_reports(run_id) {
            reports.deliver(report);
        }
    }

    /// Every subagent a scheduled run of `session_id` started.
    pub(super) fn run_subagents(&self, session_id: Uuid) -> Vec<Uuid> {
        run_subagents_of(&self.state.sessions, session_id, |_| true)
    }

    /// Deletes the subagents of earlier runs. They stay readable until the
    /// task runs again; without this, a frequent task would pile them up.
    fn remove_finished_run_subagents(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        // One the user is looking at goes with a later run.
        let open = self.side_chat.composer_target;
        let finished = run_subagents_of(&self.state.sessions, session_id, |child| {
            !child.is_busy()
                && open != Some(child.id)
                && !self.submission_preparations.contains(&child.id)
        });
        for child_id in finished {
            self.remove_side_chat(child_id, cx);
        }
    }

    pub(super) fn tick_automation_scheduler(&mut self, cx: &mut Context<Self>) {
        let pending = self
            .automation_checks
            .pending
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for session_id in pending {
            self.try_deliver_automation_update(session_id, cx);
        }

        if self.automation_checks.in_flight.len() >= MAX_CONCURRENT_AUTOMATION_RUNS {
            return;
        }
        let now = unix_time();
        let mut due_ids = Vec::new();
        let mut deferred_any = false;

        for session in &mut self.state.sessions {
            if session.is_child() {
                continue;
            }
            let session_id = session.id;
            let busy = session.is_busy();
            let Some(automation) = session.automation.as_mut() else {
                continue;
            };
            if !automation.enabled {
                continue;
            }
            let Some(next_run) = automation.next_run_at else {
                automation.next_run_at = Some(automation.schedule.next_run_after(now));
                continue;
            };
            if now < next_run {
                continue;
            }
            if self.automation_checks.in_flight.contains_key(&session_id)
                || self.automation_checks.pending.contains_key(&session_id)
            {
                continue;
            }
            if busy {
                automation.next_run_at = Some(now.saturating_add(AUTOMATION_BUSY_DEFER_SECS));
                deferred_any = true;
                continue;
            }
            due_ids.push(session_id);
        }

        for session_id in due_ids {
            if self.automation_checks.in_flight.len() >= MAX_CONCURRENT_AUTOMATION_RUNS {
                break;
            }
            self.start_automation_run(session_id, false, cx);
        }
        if deferred_any {
            cx.notify();
        }
    }

    pub(super) fn trigger_automation_now(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if self.automation_checks.in_flight.contains_key(&session_id)
            || self.automation_checks.pending.contains_key(&session_id)
        {
            return;
        }
        if self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(AgentSession::is_busy)
        {
            self.show_info_toast(tr!("automation.outcome_skipped_busy"));
            cx.notify();
            return;
        }
        self.start_automation_run(session_id, true, cx);
    }

    /// Creates a new standalone automation with its own session, in the chosen
    /// project or in a new projectless workspace.
    pub(super) fn create_automation(
        &mut self,
        settings: AutomationSettings,
        run_immediately: bool,
        cx: &mut Context<Self>,
    ) {
        if settings.prompt.is_empty() {
            return;
        }
        if let Some(project_id) = settings.project {
            self.add_automation_session(project_id, settings, run_immediately, cx);
            return;
        }
        let workspace_label = settings.prompt.clone();
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace.request(
                        raku_client::WorkspaceOperation::CreateProjectlessWorkspace {
                            prompt: Some(workspace_label),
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
                    raku.add_automation_session(project_id, settings, run_immediately, cx);
                }
                Err(error) => {
                    raku.show_toast(tr!("errors.create_projectless_task", error = error));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn add_automation_session(
        &mut self,
        project_id: Uuid,
        settings: AutomationSettings,
        run_immediately: bool,
        cx: &mut Context<Self>,
    ) {
        let AutomationSettings {
            prompt,
            project: _,
            schedule,
            delivery,
            provider,
            model,
            reasoning_effort,
            access,
        } = settings;
        let now = unix_time();
        let mut session = AgentSession::new(project_id, provider);
        session.model = model.clone();
        session.reasoning_effort = reasoning_effort.clone();
        session.runtime_mode = AutomationAccess::resolve(access, provider)
            .launch(provider)
            .0;
        session.detail_loaded = true;
        session.set_title_from_prompt(&prompt);
        let automation = SessionAutomation::new(
            prompt,
            schedule,
            delivery,
            provider,
            model,
            reasoning_effort,
            access,
            now,
        );
        session.automation = Some(automation);
        session.updated_at = now;
        let session_id = session.id;
        self.state.push_session(session);
        self.navigation.global = Some(SidebarProjectFilter::Automations);
        self.select_session(session_id, cx);
        self.save();
        self.show_success_toast(tr!("automation.toast_created"));
        if run_immediately {
            self.trigger_automation_now(session_id, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn update_automation(
        &mut self,
        session_id: Uuid,
        settings: AutomationSettings,
        cx: &mut Context<Self>,
    ) {
        let AutomationSettings {
            prompt,
            project,
            schedule,
            delivery,
            provider,
            model,
            reasoning_effort,
            access,
        } = settings;
        if prompt.is_empty() {
            return;
        }
        let now = unix_time();
        let Some(session) = self.state.session_mut(session_id) else {
            return;
        };
        let new_project = project.filter(|project| *project != session.project_id);
        let Some(automation) = session.automation.as_mut() else {
            return;
        };
        let prompt_changed = automation.prompt.trim() != prompt;
        let delivery_changed = automation.delivery != delivery;
        let target_changed = automation.provider != provider
            || automation.model != model
            || automation.reasoning_effort != reasoning_effort
            || automation.access != access;

        automation.prompt = prompt.clone();
        automation.schedule = schedule;
        automation.delivery = delivery;
        automation.provider = provider;
        automation.model = model.clone();
        automation.reasoning_effort = reasoning_effort.clone();
        automation.access = access;
        automation.updated_at = now;
        automation.consecutive_failures = 0;
        automation.last_error = None;
        if prompt_changed || delivery_changed {
            automation.last_snapshot = None;
        }
        if automation.enabled {
            automation.next_run_at = Some(schedule.next_run_after(now));
        }

        if prompt_changed && session.title == AgentSession::DEFAULT_TITLE {
            session.auto_title = None;
            session.set_title_from_prompt(&prompt);
        }
        session.provider = provider;
        session.model = model;
        session.reasoning_effort = reasoning_effort;
        session.runtime_mode = AutomationAccess::resolve(access, provider)
            .launch(provider)
            .0;
        session.updated_at = now.max(session.updated_at);

        if prompt_changed || delivery_changed || target_changed {
            self.cancel_automation_run(session_id, cx);
        }

        self.save();
        self.show_success_toast(tr!("automation.toast_saved"));
        if let Some(project_id) = new_project
            && let Some(session_move::MoveNotice::Refused(reason)) =
                self.relocate_session(session_id, project_id, cx)
        {
            self.show_toast(reason);
        }
        cx.notify();
    }

    /// Pauses the scheduled tasks of a project the user removed and stops
    /// their runs. They stay under Scheduled, where one can be moved to
    /// another project or resumed. Returns whether there was one to pause.
    pub(super) fn pause_automations_in_project(
        &mut self,
        project_id: Uuid,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = unix_time();
        let mut paused = false;
        for (session_id, enabled) in automations_in_project(&self.state.sessions, project_id) {
            // A paused task can have a run too, started with Run now.
            self.cancel_automation_run(session_id, cx);
            if enabled
                && let Some(session) = self.state.session_mut(session_id)
                && let Some(automation) = session.automation.as_mut()
            {
                automation.set_enabled(false, now);
                session.updated_at = now.max(session.updated_at);
                paused = true;
            }
        }
        paused
    }

    /// The project a scheduled task runs in, if it has one.
    pub(super) fn automation_project_name(&self, session: &AgentSession) -> Option<String> {
        self.state
            .projects
            .iter()
            .find(|project| project.id == session.project_id && !project.is_projectless())
            .map(Project::display_name)
    }

    pub(super) fn set_automation_enabled(
        &mut self,
        session_id: Uuid,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let now = unix_time();
        let Some(session) = self.state.session_mut(session_id) else {
            return;
        };
        let Some(automation) = session.automation.as_mut() else {
            return;
        };
        automation.set_enabled(enabled, now);
        session.updated_at = now.max(session.updated_at);

        self.save();
        self.show_info_toast(if enabled {
            tr!("automation.toast_resumed")
        } else {
            tr!("automation.toast_paused")
        });
        cx.notify();
    }

    /// Starts one run and reports whether it is now in flight, so the
    /// scheduler counts only real starts against its concurrency limit.
    fn start_automation_run(
        &mut self,
        session_id: Uuid,
        manual: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return false;
        };
        let Some(automation) = session.automation.as_ref() else {
            return false;
        };
        if session.is_child() || automation.prompt.trim().is_empty() {
            return false;
        }

        let provider = automation.provider;
        let delivery = automation.delivery;
        let access = automation.access;
        let reasoning_effort = automation.reasoning_effort.clone();
        let model = automation.model.clone().or_else(|| {
            self.provider_probe(provider)
                .and_then(ProviderProbe::preferred_model)
                .map(|model| model.id.clone())
        });
        let binary = self
            .probes
            .iter()
            .find(|probe| probe.provider == provider)
            .and_then(|probe| probe.path.clone());
        let Some(binary) = binary else {
            let error = tr!(
                "errors.provider_not_found",
                provider = provider.display_name()
            );
            if manual {
                self.show_toast(error);
                cx.notify();
            } else if self.provider_detection_remaining == 0 && self.provider_detection_completed {
                self.record_automation_failure(session_id, 0, error, Vec::new(), false, cx);
            }
            return false;
        };

        let cwd = self
            .workspace_path_for_session(session)
            .map(std::path::Path::to_path_buf)
            .or_else(crate::projectless::workspace_root)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let resolved_access = AutomationAccess::resolve(access, provider);
        let (mode, read_only) = resolved_access.launch(provider);
        let project_id = session.project_id;
        let timeout = resolved_access.time_limit();
        let acting = (!read_only).then(|| ActingRun {
            provider,
            model: model.clone(),
            reasoning_effort: reasoning_effort.clone(),
            mode,
        });
        let options = DriverStartOptions {
            binary,
            cwd,
            mode,
            plan_mode: false,
            model,
            reasoning_effort,
            service_tier: None,
            context_window: None,
            agent_preset: None,
            provider_cursor: None,
            read_only,
            subagent: if read_only {
                Default::default()
            } else {
                let agents = self.subagent_tool_agents(provider);
                crate::model::SubagentLaunch {
                    child: true,
                    scheduled: Some(project_id),
                    delegates: !agents.is_empty(),
                    agents,
                    ..Default::default()
                }
            },
            host_tools: if read_only {
                Default::default()
            } else {
                host_tools::enabled_host_tools(
                    provider,
                    false,
                    crate::simulator::xcode::is_available(),
                )
            },
        };
        let now = unix_time();
        let language = automation_reply_language(self.state.language);
        let run_prompt = match delivery {
            AutomationDeliveryMode::Always => build_automation_always_prompt(
                !read_only,
                language,
                &automation.prompt,
                automation.last_checked_at,
                now,
            ),
            AutomationDeliveryMode::OnlyWhenChanged => build_automation_change_prompt(
                !read_only,
                language,
                &automation.prompt,
                automation.last_snapshot.as_deref(),
                automation.last_checked_at,
                now,
            ),
        };
        let needs_hydration = !session.detail_loaded;
        let daemon = self.daemon.clone();

        if let Some(session_mut) = self.state.session_mut(session_id)
            && let Some(automation_mut) = session_mut.automation.as_mut()
            && automation_mut.enabled
        {
            automation_mut.next_run_at = Some(automation_mut.schedule.next_run_after(now));
        }

        self.remove_finished_run_subagents(session_id, cx);
        self.automation_checks.next_generation += 1;
        let generation = self.automation_checks.next_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let driver_slot = Arc::new(Mutex::new(None));
        let run_id = Uuid::new_v4();
        let reports = Arc::new(RunReports::new());
        let progress_slot = RunProgressSlot::new(self.event_wake_tx.clone());
        self.automation_checks.in_flight.insert(
            session_id,
            InFlightAutomationRun {
                generation,
                run_id,
                acting,
                reports: reports.clone(),
                cancel: cancel.clone(),
                driver: driver_slot.clone(),
                started_at: now,
                progress: RunProgress::default(),
                progress_slot: progress_slot.clone(),
            },
        );
        cx.notify();

        let background = self.background_executor.clone();
        cx.spawn(async move |this, cx| {
            let outcome = background
                .spawn(async move {
                    execute_automation_run(
                        daemon,
                        session_id,
                        run_id,
                        generation,
                        needs_hydration,
                        manual,
                        delivery,
                        provider,
                        options,
                        run_prompt,
                        timeout,
                        cancel,
                        driver_slot,
                        reports,
                        progress_slot,
                    )
                })
                .await;
            let _ = this.update(cx, |raku, cx| {
                raku.apply_automation_run_outcome(outcome, cx);
            });
        })
        .detach();
        true
    }

    fn apply_automation_run_outcome(
        &mut self,
        outcome: AutomationRunOutcomeData,
        cx: &mut Context<Self>,
    ) {
        let AutomationRunOutcomeData {
            session_id,
            generation,
            manual,
            checked_at,
            duration_ms,
            hydrated_session,
            steps,
            result,
        } = outcome;

        if self
            .automation_checks
            .in_flight
            .get(&session_id)
            .is_none_or(|run| run.generation != generation)
        {
            return;
        }
        if let Some(run) = self.automation_checks.in_flight.remove(&session_id) {
            self.end_run_host_tools(session_id, run.run_id, cx);
        }
        // A run that timed out or failed may leave subagents working.
        self.reconcile_subagents(cx);

        let parsed = match result {
            Ok(res) if res.has_update => {
                self.automation_checks.pending.insert(
                    session_id,
                    PendingAutomationUpdate {
                        checked_at,
                        duration_ms,
                        manual,
                        outcome: res,
                        steps,
                        hydrated_session,
                        hydration_attempts: 0,
                    },
                );
                self.try_deliver_automation_update(session_id, cx);
                cx.notify();
                return;
            }
            Ok(res) => res,
            Err(error) => {
                self.record_automation_failure(
                    session_id,
                    duration_ms,
                    error.to_string(),
                    steps,
                    manual,
                    cx,
                );
                return;
            }
        };

        let Some(session) = self.state.session_mut(session_id) else {
            cx.notify();
            return;
        };
        let Some(automation) = session.automation.as_mut() else {
            cx.notify();
            return;
        };
        automation.record_run(
            checked_at,
            duration_ms,
            AutomationRunOutcome::NoUpdate,
            parsed.summary,
            parsed.snapshot,
            None,
        );
        automation.record_steps(steps);
        session.updated_at = checked_at;
        self.save();
        if manual {
            self.show_info_toast(tr!("automation.toast_no_update"));
        }
        cx.notify();
    }

    fn record_automation_failure(
        &mut self,
        session_id: Uuid,
        duration_ms: u64,
        message: String,
        steps: Vec<AutomationRunStep>,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        let now = unix_time();
        let Some(session) = self.state.session_mut(session_id) else {
            return;
        };
        let Some(automation) = session.automation.as_mut() else {
            return;
        };
        let was_enabled = automation.enabled;
        automation.record_run(
            now,
            duration_ms,
            AutomationRunOutcome::Failed,
            Some(message.clone()),
            None,
            Some(message.clone()),
        );
        automation.record_steps(steps);
        let auto_paused = was_enabled
            && !automation.enabled
            && automation.consecutive_failures >= AUTOMATION_MAX_CONSECUTIVE_FAILURES;
        session.updated_at = now;
        self.save();
        if auto_paused {
            self.show_toast(tr!("automation.toast_auto_paused"));
        } else if manual {
            self.show_toast(tr!("automation.toast_failed", error = message));
        }
        cx.notify();
    }

    fn try_deliver_automation_update(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let Some((busy, loaded, has_automation)) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| {
                (
                    session.is_busy(),
                    session.detail_loaded,
                    session.automation.is_some(),
                )
            })
        else {
            self.automation_checks.pending.remove(&session_id);
            return;
        };
        if !has_automation {
            self.automation_checks.pending.remove(&session_id);
            return;
        }
        if busy || self.ending_checkpoint_pending(session_id) {
            if let Some(pending) = self.automation_checks.pending.get_mut(&session_id) {
                pending.hydrated_session = None;
            }
            return;
        }
        if !loaded {
            let hydrated = self
                .automation_checks
                .pending
                .get_mut(&session_id)
                .and_then(|pending| pending.hydrated_session.take());
            match hydrated {
                Some(hydrated) => self.adopt_automation_hydration(hydrated, cx),
                None => {
                    self.hydrate_for_automation_update(session_id, cx);
                    return;
                }
            }
        }
        let Some(pending) = self.automation_checks.pending.remove(&session_id) else {
            return;
        };
        self.deliver_automation_update(session_id, pending, cx);
    }

    fn adopt_automation_hydration(&mut self, mut hydrated: AgentSession, cx: &mut Context<Self>) {
        let session_id = hydrated.id;
        let Some(existing) = self
            .state
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)
        else {
            return;
        };
        if existing.detail_loaded {
            return;
        }
        hydrated.automation = existing.automation.take();
        *existing = hydrated;
        if self.state.selected_session == Some(session_id) {
            self.reset_visible_state();
            self.reset_transcript_rows(self.transcript_row_count());
            self.refresh_composer_sources(cx);
        }
    }

    fn hydrate_for_automation_update(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        if self.session_hydrations.contains(&session_id)
            || !self.automation_checks.hydrating.insert(session_id)
        {
            return;
        }
        let daemon = self.daemon.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(
                    async move { raku_client::persistence::hydrate_session(&daemon, session_id) },
                )
                .await;
            let _ = this.update(cx, |raku, cx| {
                raku.automation_checks.hydrating.remove(&session_id);
                if !raku.automation_checks.pending.contains_key(&session_id) {
                    return;
                }
                match result {
                    Ok(Some(session)) => {
                        raku.adopt_automation_hydration(session, cx);
                        raku.try_deliver_automation_update(session_id, cx);
                    }
                    Ok(None) => {
                        raku.automation_checks.pending.remove(&session_id);
                    }
                    Err(error) => {
                        let Some(pending) = raku.automation_checks.pending.get_mut(&session_id)
                        else {
                            return;
                        };
                        pending.hydration_attempts += 1;
                        if pending.hydration_attempts < AUTOMATION_DELIVERY_MAX_HYDRATION_ATTEMPTS {
                            return;
                        }
                        if let Some(pending) = raku.automation_checks.pending.remove(&session_id) {
                            raku.record_automation_failure(
                                session_id,
                                pending.duration_ms,
                                format!("could not load the scheduled task to deliver an update: {error}"),
                                pending.steps,
                                pending.manual,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn deliver_automation_update(
        &mut self,
        session_id: Uuid,
        pending: PendingAutomationUpdate,
        cx: &mut Context<Self>,
    ) {
        let PendingAutomationUpdate {
            checked_at,
            duration_ms,
            manual,
            outcome,
            steps,
            ..
        } = pending;
        let previous_kinds = self.snapshot_selected_transcript_rows(session_id);
        let Some(session) = self.state.session_mut(session_id) else {
            return;
        };
        let Some(automation) = session.automation.as_mut() else {
            return;
        };
        automation.record_run(
            checked_at,
            duration_ms,
            AutomationRunOutcome::Updated,
            outcome.summary.clone(),
            outcome.snapshot,
            None,
        );
        automation.record_steps(steps);
        let body = outcome
            .message
            .or_else(|| outcome.summary.clone())
            .unwrap_or_default();
        let delivered_at = unix_time();
        let pill_label = tr!(
            "automation.update_pill",
            time = format_automation_timestamp(checked_at)
        );
        session
            .messages
            .push(Message::new(MessageRole::System, pill_label));
        session
            .messages
            .push(Message::new(MessageRole::Assistant, body));
        session.last_reply_at = Some(delivered_at);
        session.updated_at = delivered_at;
        let notification_body = outcome
            .summary
            .unwrap_or_else(|| tr!("automation.notification_body"));

        let selected = self.state.selected_session == Some(session_id);
        let pending_same = self
            .pending_session_activation
            .as_ref()
            .map(|pending| pending.session_id)
            == Some(session_id);
        if !selected && !pending_same {
            self.finished_session_ids.insert(session_id);
        }
        if let Some(title) = self.automation_notification_title(session_id, cx) {
            crate::platform::show_task_notification(
                &task_notification_tag(session_id),
                &title,
                &notification_body,
            );
        }
        if let Some(previous_kinds) = previous_kinds.as_deref() {
            self.splice_transcript_rows_after_visibility_change(previous_kinds);
        }

        if manual {
            self.show_info_toast(tr!("automation.toast_updated"));
        }
        self.save();
        cx.notify();
    }

    fn automation_notification_title(
        &self,
        session_id: Uuid,
        cx: &Context<Self>,
    ) -> Option<String> {
        let session = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)?;
        if session.is_child() {
            return None;
        }
        if cx.active_window().is_some() && self.state.selected_session == Some(session_id) {
            return None;
        }
        let task = localized_session_title(session);
        Some(format!("{} · {task}", tr!("automation.title")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentTurn, TurnStatus};

    #[test]
    fn parses_always_run_response_and_rejects_empty() {
        let parsed = parse_always_run_response("## Morning Digest\n- Item A\n- Item B")
            .expect("valid markdown");
        assert!(parsed.has_update);
        assert_eq!(parsed.summary.as_deref(), Some("Morning Digest"));
        assert_eq!(
            parsed.message.as_deref(),
            Some("## Morning Digest\n- Item A\n- Item B")
        );
        assert!(parsed.snapshot.is_none());
        assert!(parse_always_run_response("   \n\t ").is_err());
    }

    #[test]
    fn always_prompt_has_no_xml_output_protocol() {
        let prompt = build_automation_always_prompt(
            false,
            "English",
            "Summarize top HN posts",
            Some(1_700_000_000),
            1_700_003_600,
        );
        assert!(prompt.contains("<instructions>\nSummarize top HN posts\n</instructions>"));
        assert!(!prompt.contains("<has_update>"));
        assert!(!prompt.contains("<previous_snapshot>"));
    }

    #[test]
    fn change_prompt_includes_snapshot_protocol() {
        let prompt = build_automation_change_prompt(
            true,
            "English",
            "Watch release notes",
            Some("v1.0"),
            Some(1_700_000_000),
            1_700_003_600,
        );
        assert!(prompt.contains("<monitoring_target>\nWatch release notes\n</monitoring_target>"));
        assert!(prompt.contains("<previous_snapshot>\nv1.0\n</previous_snapshot>"));
        assert!(prompt.contains("<has_update>true or false</has_update>"));
    }

    #[test]
    fn parses_fenced_json_change_probe_response() {
        let raw = "Here is the result:\n```json\n{\"has_update\": true, \"summary\": \"v2.0 released\", \"message\": \"## v2.0\\nNew release\", \"snapshot\": \"latest=v2.0\"}\n```";
        let parsed = parse_change_probe_response(raw).expect("valid json");
        assert!(parsed.has_update);
        assert_eq!(parsed.summary.as_deref(), Some("v2.0 released"));
        assert_eq!(parsed.message.as_deref(), Some("## v2.0\nNew release"));
        assert_eq!(parsed.snapshot.as_deref(), Some("latest=v2.0"));
    }

    #[test]
    fn parses_no_update_and_clears_message() {
        let raw = "{\"has_update\": false, \"summary\": \"Still v1.9\", \"message\": \"ignored\", \"snapshot\": \"latest=v1.9\"}";
        let parsed = parse_change_probe_response(raw).expect("valid json");
        assert!(!parsed.has_update);
        assert!(parsed.message.is_none());
        assert_eq!(parsed.summary.as_deref(), Some("Still v1.9"));
        assert_eq!(parsed.snapshot.as_deref(), Some("latest=v1.9"));
    }

    #[test]
    fn rejects_invalid_change_probe_response() {
        assert!(parse_change_probe_response("no json here").is_err());
        assert!(parse_change_probe_response("   ").is_err());
        let error = parse_change_probe_response("{\"has_update\": tru}")
            .expect_err("invalid json")
            .to_string();
        assert!(error.starts_with("scheduled check reply has no <has_update> tag or valid JSON: "));
    }

    #[test]
    fn parses_tagged_probe_response_verbatim() {
        let raw = "<has_update>true</has_update>\n<summary>SEC 调查焦点为\"会计处理\"</summary>\n<message>\n## 更新\n\n- **[P0]** 他说 \"go\"\n- line \\n stays\n</message>\n<snapshot>NVDA 125.53</snapshot>";
        let parsed = parse_change_probe_response(raw).expect("tagged reply");
        assert!(parsed.has_update);
        assert_eq!(
            parsed.summary.as_deref(),
            Some("SEC 调查焦点为\"会计处理\"")
        );
        assert_eq!(
            parsed.message.as_deref(),
            Some("## 更新\n\n- **[P0]** 他说 \"go\"\n- line \\n stays")
        );
        assert_eq!(parsed.snapshot.as_deref(), Some("NVDA 125.53"));
    }

    #[test]
    fn repairs_bare_quotes_inside_string_values() {
        let raw = "```json\n{\n  \"has_update\": true,\n  \"summary\": \"SEC 调查焦点首次明确为\"会计处理\"，NVDA 暴跌\",\n  \"message\": \"## 更新\\n- 「会计处理」\",\n  \"snapshot\": \"他说 \"go\" 了\"\n}\n```";
        let parsed = parse_change_probe_response(raw).expect("repaired json");
        assert!(parsed.has_update);
        assert_eq!(
            parsed.summary.as_deref(),
            Some("SEC 调查焦点首次明确为\"会计处理\"，NVDA 暴跌")
        );
        assert_eq!(parsed.message.as_deref(), Some("## 更新\n- 「会计处理」"));
        assert_eq!(parsed.snapshot.as_deref(), Some("他说 \"go\" 了"));
    }

    #[test]
    fn attaches_only_unseen_automation_updates_after_last_turn() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let turn_id = Uuid::new_v4();
        session.turns.push(AgentTurn {
            id: turn_id,
            turn_count: 1,
            status: TurnStatus::Completed,
            provider_turn_started: true,
            provider_continuations: 0,
            provider_initiated: false,
            provider_resume_at: None,
            model: None,
            reasoning_effort: None,
            group_route: None,
            started_at: 100,
            completed_at: Some(120),
            checkpoint: None,
        });
        session.messages.push(Message {
            id: Uuid::new_v4(),
            turn_id: Some(turn_id),
            role: MessageRole::Assistant,
            content: "old reply".into(),
            display_content: None,
            attachments: Vec::new(),
            tokens: Vec::new(),
            created_at: 120,
            streaming: false,
            error: None,
            speaker: None,
            reply_to: None,
        });
        session.messages.push(Message {
            id: Uuid::new_v4(),
            turn_id: None,
            role: MessageRole::System,
            content: "Automation run".into(),
            display_content: None,
            attachments: Vec::new(),
            tokens: Vec::new(),
            created_at: 200,
            streaming: false,
            error: None,
            speaker: None,
            reply_to: None,
        });
        session.messages.push(Message {
            id: Uuid::new_v4(),
            turn_id: None,
            role: MessageRole::Assistant,
            content: "Fresh digest".into(),
            display_content: None,
            attachments: Vec::new(),
            tokens: Vec::new(),
            created_at: 200,
            streaming: false,
            error: None,
            speaker: None,
            reply_to: None,
        });

        let submission = ComposerSubmission::plain("Summarize item 1".into());
        let attached = attach_unseen_automation_updates(&session, submission);
        assert!(attached.prompt.contains("<automation_updates>"));
        assert!(attached.prompt.contains("Fresh digest"));
        assert!(!attached.prompt.contains("old reply"));
        assert_eq!(
            attached.display_content.as_deref(),
            Some("Summarize item 1")
        );
    }

    #[test]
    fn automation_auto_pauses_after_consecutive_failures() {
        let mut automation = SessionAutomation::new(
            "Check feed".into(),
            AutomationSchedule::EveryMinutes { minutes: 15 },
            AutomationDeliveryMode::Always,
            ProviderKind::Codex,
            None,
            None,
            AutomationAccessMode::ReadOnly,
            1_000,
        );
        for i in 1..=AUTOMATION_MAX_CONSECUTIVE_FAILURES {
            automation.record_run(
                1_000 + i as u64 * 60,
                100,
                AutomationRunOutcome::Failed,
                Some("boom".into()),
                None,
                Some("boom".into()),
            );
        }
        assert!(!automation.enabled);
        assert!(automation.next_run_at.is_none());
        assert_eq!(
            automation.consecutive_failures,
            AUTOMATION_MAX_CONSECUTIVE_FAILURES
        );
    }

    #[test]
    fn automation_access_resolves_read_only_and_read_write_modes() {
        assert_eq!(
            AutomationAccess::resolve(AutomationAccessMode::ReadOnly, ProviderKind::Codex),
            AutomationAccess::ReadOnly
        );
        for provider in ProviderKind::ALL {
            let resolved = AutomationAccess::resolve(AutomationAccessMode::ReadWrite, provider);
            match resolved {
                AutomationAccess::Acting(mode) => {
                    assert!(provider.validate_access_mode(mode).is_ok());
                    assert!(!resolved.launch(provider).1);
                }
                AutomationAccess::NoUnattendedMode(p) => {
                    assert_eq!(p, provider);
                    assert!(resolved.launch(provider).1);
                }
                AutomationAccess::ReadOnly => panic!("unexpected ReadOnly for ReadWrite"),
            }
        }
    }

    /// A provider that plays one scripted turn per prompt.
    struct ScriptedDriver {
        turns: Mutex<std::collections::VecDeque<Vec<DriverEvent>>>,
        events: crossbeam_channel::Sender<DriverEvent>,
        prompts: Arc<Mutex<Vec<String>>>,
        responses: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl driver::DriverControl for ScriptedDriver {
        fn capabilities(&self) -> raku_protocol::capabilities::RuntimeCapabilities {
            Default::default()
        }
        fn prompt(&self, prompt: String) {
            self.prompts.lock().push(prompt);
            for event in self.turns.lock().pop_front().expect("an unexpected prompt") {
                let _ = self.events.send(event);
            }
        }
        fn cancel(&self) {}
        fn respond(&self, request_id: String, option_id: String) {
            self.responses.lock().push((request_id, option_id));
        }
        fn rollback(&self, _: usize) -> anyhow::Result<Option<crate::model::ProviderResumeCursor>> {
            Ok(None)
        }
    }

    struct ScriptedRun {
        result: Result<String, String>,
        prompts: Vec<String>,
        responses: Vec<(String, String)>,
        progress: Option<RunProgress>,
    }

    fn run_script(
        reports: &RunReports,
        limit: Duration,
        cancelled: bool,
        turns: Vec<Vec<DriverEvent>>,
    ) -> ScriptedRun {
        let (sender, receiver) = crossbeam_channel::unbounded();
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let responses = Arc::new(Mutex::new(Vec::new()));
        let handle = DriverHandle::from_control(Arc::new(ScriptedDriver {
            turns: Mutex::new(turns.into()),
            events: sender,
            prompts: prompts.clone(),
            responses: responses.clone(),
        }));
        let progress = RunProgressSlot::new(smol::channel::bounded(1).0);
        let result = drive_automation_run(
            &handle,
            &receiver,
            reports,
            "fetch".into(),
            Instant::now() + limit,
            &AtomicBool::new(cancelled),
            &mut RunLog::new(progress.clone()),
        )
        .map_err(|error| error.to_string());
        ScriptedRun {
            result,
            prompts: std::mem::take(&mut *prompts.lock()),
            responses: std::mem::take(&mut *responses.lock()),
            progress: progress.take(),
        }
    }

    const AMPLE: Duration = Duration::from_secs(30);

    fn text(text: &str) -> DriverEvent {
        DriverEvent::TextDelta(text.into())
    }

    fn finished(success: bool) -> DriverEvent {
        DriverEvent::TurnFinished {
            success,
            summary: None,
            completion_token: None,
        }
    }

    fn permission(options: &[(&str, bool)]) -> DriverEvent {
        DriverEvent::Permission {
            request_id: "ask".into(),
            title: String::new(),
            detail: String::new(),
            options: options
                .iter()
                .map(|(id, allow)| crate::model::PermissionOption {
                    id: (*id).into(),
                    label: (*id).into(),
                    allow: *allow,
                })
                .collect(),
        }
    }

    #[test]
    fn a_run_replies_with_the_text_of_its_turn() {
        let run = run_script(
            &RunReports::new(),
            AMPLE,
            false,
            vec![vec![text("Two new "), text("articles"), finished(true)]],
        );
        assert_eq!(run.result.as_deref(), Ok("Two new articles"));
        assert_eq!(run.prompts, ["fetch"]);
    }

    #[test]
    fn a_run_waits_for_every_report_and_replies_with_what_follows_them() {
        let reports = RunReports::new();
        reports.expect();
        reports.expect();
        reports.deliver("first".into());
        let run = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                reports.deliver("second".into());
            });
            run_script(
                &reports,
                AMPLE,
                false,
                vec![
                    vec![text("Waiting for them"), finished(true)],
                    vec![text("Both are in"), finished(true)],
                ],
            )
        });
        assert_eq!(run.result.as_deref(), Ok("Both are in"));
        assert_eq!(run.prompts, ["fetch", "first\n\nsecond"]);
    }

    #[test]
    fn a_waiting_run_says_so_and_keeps_its_steps() {
        let reports = RunReports::new();
        reports.expect();
        let step = DriverEvent::Activity {
            id: Some("call".into()),
            kind: crate::model::ActivityKind::Command,
            title: "make".into(),
            detail: None,
            complete: true,
        };
        // Longer than the pause between two updates.
        let limit = STREAM_FRAME_INTERVAL * 3;
        let run = run_script(
            &reports,
            limit,
            false,
            vec![vec![step, text("Waiting"), finished(true)]],
        );
        let progress = run.progress.unwrap();
        assert_eq!(progress.phase(), RunPhase::WaitingForSubagents);
        assert_eq!(progress.step_count(), 1);
    }

    #[test]
    fn a_run_whose_agent_dies_while_it_waits_fails_at_once() {
        let reports = RunReports::new();
        reports.expect();
        let started = Instant::now();
        let run = run_script(
            &reports,
            AMPLE,
            false,
            vec![vec![
                text("Waiting"),
                finished(true),
                DriverEvent::ProcessExited,
            ]],
        );
        assert!(run.result.unwrap_err().contains("exited"));
        assert!(started.elapsed() < AMPLE / 2);
    }

    #[test]
    fn half_a_reply_is_a_failure_and_never_posted() {
        for ending in [
            vec![finished(false)],
            vec![DriverEvent::ProcessExited],
            vec![DriverEvent::Error("overloaded".into()), finished(false)],
        ] {
            let overloaded = ending.len() == 2;
            let mut turn = vec![text("The first article is")];
            turn.extend(ending);
            let error = run_script(&RunReports::new(), AMPLE, false, vec![turn])
                .result
                .unwrap_err();
            assert!(!error.contains("article"), "{error}");
            assert_eq!(error == "overloaded", overloaded, "{error}");
        }
    }

    #[test]
    fn an_error_fails_a_run_only_if_no_reply_followed() {
        let error = || DriverEvent::Error("retrying".into());
        let run = |turn| run_script(&RunReports::new(), AMPLE, false, vec![turn]).result;
        assert_eq!(
            run(vec![error(), text("Done"), finished(true)]).as_deref(),
            Ok("Done")
        );
        assert_eq!(run(vec![error(), finished(true)]), Err("retrying".into()));
    }

    #[test]
    fn a_run_ends_at_its_limit_and_when_it_is_cancelled() {
        let short = Duration::from_millis(30);
        let working = run_script(&RunReports::new(), short, false, vec![vec![text("Hm")]]);
        assert_eq!(working.result, Err("scheduled run timed out".into()));

        let reports = RunReports::new();
        reports.expect();
        let waiting = run_script(&reports, short, false, vec![vec![finished(true)]]);
        assert!(waiting.result.unwrap_err().contains("its subagents"));

        let cancelled = run_script(&RunReports::new(), AMPLE, true, Vec::new());
        assert!(cancelled.result.unwrap_err().contains("cancelled"));
        assert!(cancelled.prompts.is_empty());
    }

    #[test]
    fn a_run_declines_permissions_and_fails_if_it_cannot() {
        let run = run_script(
            &RunReports::new(),
            AMPLE,
            false,
            vec![vec![
                permission(&[("allow", true), ("deny", false)]),
                text("Skipped it"),
                finished(true),
            ]],
        );
        assert_eq!(run.result.as_deref(), Ok("Skipped it"));
        assert_eq!(run.responses, [("ask".to_owned(), "deny".to_owned())]);

        let run = run_script(
            &RunReports::new(),
            AMPLE,
            false,
            vec![vec![permission(&[("allow", true)])]],
        );
        assert!(run.result.unwrap_err().contains("permission"));
        assert!(run.responses.is_empty());
    }

    fn scheduled_session(project_id: Uuid) -> AgentSession {
        let mut session = AgentSession::new(project_id, ProviderKind::Claude);
        session.automation = Some(SessionAutomation::new(
            "Fetch new articles".into(),
            AutomationSchedule::default(),
            AutomationDeliveryMode::Always,
            ProviderKind::Claude,
            None,
            None,
            AutomationAccessMode::ReadOnly,
            1,
        ));
        session
    }

    #[test]
    fn only_subagents_of_scheduled_runs_are_cleaned_up() {
        let task = scheduled_session(Uuid::new_v4());
        let child = |parent: &AgentSession, scheduled_run| {
            let mut child = AgentSession::new(parent.project_id, ProviderKind::Pi);
            child.subagent = Some(crate::model::SubagentOrigin {
                parent_session_id: parent.id,
                call_id: None,
                agent: "explore".into(),
                description: "Read a page".into(),
                read_only: true,
                background: false,
                delivered: false,
                worked_seconds: None,
                resumed_calls: Vec::new(),
                scheduled_run,
            });
            child
        };
        let run = Some(Uuid::new_v4());
        let finished = child(&task, run);
        let open = child(&task, run);
        let mut busy = child(&task, run);
        busy.begin_turn("read");
        busy.status = SessionStatus::Working;
        let own = child(&task, None);
        let elsewhere = child(&scheduled_session(Uuid::new_v4()), run);
        let sessions = [
            task.clone(),
            finished.clone(),
            open.clone(),
            busy.clone(),
            own,
            elsewhere,
        ];

        assert_eq!(
            run_subagents_of(&sessions, task.id, |_| true),
            [finished.id, open.id, busy.id]
        );
        assert_eq!(
            run_subagents_of(&sessions, task.id, |child| {
                !child.is_busy() && child.id != open.id
            }),
            [finished.id]
        );
    }

    #[test]
    fn removing_a_project_reaches_its_paused_tasks_too() {
        let project = Uuid::new_v4();
        let enabled = scheduled_session(project);
        let mut paused = scheduled_session(project);
        paused.automation.as_mut().unwrap().set_enabled(false, 2);
        let sessions = [
            enabled.clone(),
            paused.clone(),
            AgentSession::new(project, ProviderKind::Claude),
            scheduled_session(Uuid::new_v4()),
        ];
        assert_eq!(
            automations_in_project(&sessions, project),
            [(enabled.id, true), (paused.id, false)]
        );
    }

    #[test]
    fn a_daemon_copy_from_before_an_edit_does_not_undo_it() {
        let mut stored = scheduled_session(Uuid::new_v4());
        stored.updated_at = 40;
        stored.runtime_mode = AutomationAccess::ReadOnly.launch(ProviderKind::Claude).0;
        let original = stored.clone();
        let mut local = stored.clone();
        local.updated_at = 42;
        let edited = local.automation.as_mut().unwrap();
        edited.prompt = "Fetch and summarize".into();
        edited.model = Some("claude-test".into());
        edited.access = AutomationAccessMode::ReadWrite;

        assert!(keep_newer_automation(&local, &mut stored));
        assert_eq!(stored.automation, local.automation);
        assert_eq!(stored.updated_at, 42);
        assert_eq!(stored.model.as_deref(), Some("claude-test"));
        assert_eq!(
            stored.runtime_mode,
            AutomationAccess::resolve(AutomationAccessMode::ReadWrite, ProviderKind::Claude)
                .launch(ProviderKind::Claude)
                .0
        );
        assert!(!keep_newer_automation(&local, &mut stored), "nothing left");

        // An edit from elsewhere that the daemon already has wins.
        let mut newer = original.clone();
        newer.updated_at = 50;
        assert!(!keep_newer_automation(&local, &mut newer));
        assert_eq!(newer.automation, original.automation);
    }

    #[test]
    fn rescheduling_leaves_the_model_picked_in_the_chat() {
        let mut stored = scheduled_session(Uuid::new_v4());
        stored.updated_at = 40;
        let mut local = stored.clone();
        stored.model = Some("picked-in-chat".into());
        local.updated_at = 42;
        local.automation.as_mut().unwrap().schedule =
            AutomationSchedule::Daily { hour: 7, minute: 0 };

        assert!(keep_newer_automation(&local, &mut stored));
        assert_eq!(stored.automation, local.automation);
        assert_eq!(stored.model.as_deref(), Some("picked-in-chat"));
    }

    #[test]
    fn runs_that_can_act_get_more_time() {
        let limit = |access| AutomationAccess::resolve(access, ProviderKind::Claude).time_limit();
        assert_eq!(
            limit(AutomationAccessMode::ReadOnly),
            AUTOMATION_READ_ONLY_LIMIT
        );
        assert_eq!(
            limit(AutomationAccessMode::ReadWrite),
            AUTOMATION_ACTING_LIMIT
        );
    }

    #[test]
    fn interval_schedule_supports_one_minute_and_clamps_zero() {
        assert_eq!(
            AutomationSchedule::EveryMinutes { minutes: 1 }.next_run_after(1_000),
            1_060
        );
        assert_eq!(
            AutomationSchedule::EveryMinutes { minutes: 0 }.next_run_after(1_000),
            1_060
        );
    }
}
