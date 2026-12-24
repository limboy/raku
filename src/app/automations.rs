//! Standalone scheduled automations: each automation owns its own session
//! backed by a projectless workspace, runs on a schedule in a fresh isolated
//! context using its configured provider, model, reasoning effort, and access
//! mode, and delivers results into its session transcript.

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone as _};
use parking_lot::Mutex;
use serde::Deserialize;

use super::sidebar::localized_session_title;
use super::*;
use crate::model::{
    AUTOMATION_MAX_CONSECUTIVE_FAILURES, AutomationAccessMode, AutomationDeliveryMode,
    AutomationRunOutcome, AutomationSchedule, DriverEvent, Message, MessageRole, ProviderKind,
    SessionAutomation,
};

/// How often the in-app scheduler wakes to check for due automations.
const AUTOMATION_SCHEDULER_TICK_INTERVAL: Duration = Duration::from_secs(5);
/// Hard upper bound for a single isolated read-only automation run.
const AUTOMATION_READ_ONLY_TIMEOUT: Duration = Duration::from_secs(180);
/// Upper bound for a run that may act: a CLI it runs (a sync, a build, a
/// report) can legitimately take minutes.
const AUTOMATION_ACTING_TIMEOUT: Duration = Duration::from_secs(10 * 60);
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
    cancel: Arc<AtomicBool>,
    driver: Arc<Mutex<Option<DriverHandle>>>,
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

struct PendingAutomationUpdate {
    checked_at: u64,
    duration_ms: u64,
    manual: bool,
    outcome: AutomationRunResult,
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
) -> AutomationRunOutcomeData {
    let started = Instant::now();
    let probe_session_id = Uuid::new_v4();
    let (wake_tx, _wake_rx) = smol::channel::bounded(1);
    let (event_tx, event_rx) = driver::event_channel(wake_tx);

    let run = || -> anyhow::Result<AutomationRunResult> {
        let handle = driver::start_remote(
            daemon.clone(),
            probe_session_id,
            provider,
            options,
            event_tx,
        )?;
        *driver_slot.lock() = Some(handle.clone());
        let stop = |handle: &DriverHandle| {
            driver_slot.lock().take();
            handle.cancel();
            handle.close();
        };
        if cancel.load(AtomicOrdering::Acquire) {
            stop(&handle);
            anyhow::bail!("scheduled run cancelled");
        }
        handle.prompt(run_prompt);

        let deadline = Instant::now() + timeout;
        let mut response_text = String::new();
        let mut last_error: Option<String> = None;
        let mut finished = false;

        loop {
            if cancel.load(AtomicOrdering::Acquire) {
                stop(&handle);
                anyhow::bail!("scheduled run cancelled");
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                stop(&handle);
                match last_error {
                    Some(error) => anyhow::bail!("scheduled run timed out: {error}"),
                    None => anyhow::bail!("scheduled run timed out"),
                }
            };
            match event_rx.recv_timeout(remaining.min(Duration::from_millis(500))) {
                Ok(DriverEvent::TextDelta(delta)) => response_text.push_str(&delta),
                Ok(DriverEvent::TurnFinished {
                    success, summary, ..
                }) => {
                    finished = true;
                    if !success {
                        last_error = summary.or(last_error).or_else(|| {
                            Some("provider ended scheduled run unsuccessfully".to_owned())
                        });
                    }
                    break;
                }
                Ok(DriverEvent::Error(error)) => {
                    last_error = Some(error);
                }
                Ok(DriverEvent::ProcessExited) => {
                    break;
                }
                Ok(DriverEvent::Permission {
                    request_id,
                    options,
                    ..
                }) => {
                    if let Some(reject) = options.iter().find(|opt| {
                        let lower = opt.label.to_lowercase();
                        lower.contains("deny")
                            || lower.contains("reject")
                            || lower.contains("cancel")
                    }) {
                        handle.respond(request_id, reject.id.clone());
                    } else {
                        stop(&handle);
                        anyhow::bail!("scheduled run requested interactive permission");
                    }
                }
                Ok(DriverEvent::UserInputRequested { .. })
                | Ok(DriverEvent::PlanProposed { .. }) => {
                    stop(&handle);
                    anyhow::bail!("scheduled run requested interactive user input");
                }
                Ok(_) => {}
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }

        driver_slot.lock().take();
        handle.close();

        if !finished && response_text.trim().is_empty() {
            anyhow::bail!(
                "{}",
                last_error.unwrap_or_else(|| "scheduled run exited before completing".to_owned())
            );
        }
        if let Some(error) = last_error
            && response_text.trim().is_empty()
        {
            anyhow::bail!("{error}");
        }

        match delivery {
            AutomationDeliveryMode::Always => parse_always_run_response(&response_text),
            AutomationDeliveryMode::OnlyWhenChanged => parse_change_probe_response(&response_text),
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

    /// Stops any run for `session_id` and drops an update it found but has not
    /// delivered. Called when the automation is removed or retargeted, or its
    /// session is deleted, so a superseded result can never land.
    pub(super) fn cancel_automation_run(&mut self, session_id: Uuid) {
        if let Some(run) = self.automation_checks.in_flight.remove(&session_id) {
            run.stop();
        }
        self.automation_checks.pending.remove(&session_id);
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

    /// Creates a new standalone automation backed by its own projectless
    /// workspace and session.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_automation(
        &mut self,
        prompt: String,
        schedule: AutomationSchedule,
        delivery: AutomationDeliveryMode,
        provider: ProviderKind,
        model: Option<String>,
        reasoning_effort: Option<String>,
        access: AutomationAccessMode,
        run_immediately: bool,
        cx: &mut Context<Self>,
    ) {
        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let workspace_label = prompt.clone();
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
                    let now = unix_time();
                    let mut project = Project::from_path(cwd);
                    project.name = Project::PROJECTLESS_NAME.to_owned();
                    let project_id = project.id;
                    raku.state.projects.push(project);

                    let mut session = AgentSession::new(project_id, provider);
                    session.model = model.clone();
                    session.reasoning_effort = reasoning_effort.clone();
                    session.runtime_mode = AutomationAccess::resolve(access, provider)
                        .launch(provider)
                        .0;
                    session.detail_loaded = true;
                    session.automation = Some(SessionAutomation::new(
                        prompt.clone(),
                        schedule,
                        delivery,
                        provider,
                        model,
                        reasoning_effort,
                        access,
                        now,
                    ));
                    session.set_title_from_prompt(&prompt);
                    session.updated_at = now;
                    let session_id = session.id;
                    raku.state.push_session(session);
                    raku.navigation.global = Some(SidebarProjectFilter::Automations);
                    raku.select_session(session_id, cx);
                    raku.save();
                    raku.show_success_toast(tr!("automation.toast_created"));
                    if run_immediately {
                        raku.trigger_automation_now(session_id, cx);
                    } else {
                        cx.notify();
                    }
                }
                Err(error) => {
                    raku.show_toast(tr!("errors.create_projectless_task", error = error));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn update_automation(
        &mut self,
        session_id: Uuid,
        prompt: String,
        schedule: AutomationSchedule,
        delivery: AutomationDeliveryMode,
        provider: ProviderKind,
        model: Option<String>,
        reasoning_effort: Option<String>,
        access: AutomationAccessMode,
        cx: &mut Context<Self>,
    ) {
        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let now = unix_time();
        let Some(session) = self.state.session_mut(session_id) else {
            return;
        };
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
        session.updated_at = now;

        if prompt_changed || delivery_changed || target_changed {
            self.cancel_automation_run(session_id);
        }

        self.save();
        self.show_success_toast(tr!("automation.toast_saved"));
        cx.notify();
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
        session.updated_at = now;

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
            } else if self.provider_detection_remaining == 0
                && self.provider_detection_checked_at.is_some()
            {
                self.record_automation_failure(session_id, 0, error, false, cx);
            }
            return false;
        };

        let cwd = self
            .workspace_path_for_session(session)
            .map(std::path::Path::to_path_buf)
            .or_else(crate::projectless::workspace_root)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let (mode, read_only) = AutomationAccess::resolve(access, provider).launch(provider);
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
                crate::model::SubagentLaunch {
                    child: true,
                    ..Default::default()
                }
            },
            host_tools: Default::default(),
        };
        let timeout = if read_only {
            AUTOMATION_READ_ONLY_TIMEOUT
        } else {
            AUTOMATION_ACTING_TIMEOUT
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

        self.automation_checks.next_generation += 1;
        let generation = self.automation_checks.next_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let driver_slot = Arc::new(Mutex::new(None));
        self.automation_checks.in_flight.insert(
            session_id,
            InFlightAutomationRun {
                generation,
                cancel: cancel.clone(),
                driver: driver_slot.clone(),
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
        self.automation_checks.in_flight.remove(&session_id);

        let parsed = match result {
            Ok(res) if res.has_update => {
                self.automation_checks.pending.insert(
                    session_id,
                    PendingAutomationUpdate {
                        checked_at,
                        duration_ms,
                        manual,
                        outcome: res,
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
