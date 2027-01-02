//! Says so when a running turn's provider has gone silent.
//!
//! A provider can stall without telling Raku: agy, for one, retries a dropped
//! model stream on its own for minutes. The working row keeps its clock
//! ticking all the while, so after [`QUIET_TURN_NOTICE_AFTER`] it also names
//! who has stopped answering. It only informs. Long thinking is silent too, so
//! nothing here stops or resends a turn.

use super::*;

/// Healthy turns pause for a minute or two while a model thinks out of sight.
const QUIET_TURN_NOTICE_AFTER: Duration = Duration::from_secs(3 * 60);

/// Whether an event is word from the provider about its turn. Raku polls or
/// produces the others itself, so they arrive during a stall as well.
pub(super) fn is_provider_response(event: &DriverEvent) -> bool {
    !matches!(
        event,
        DriverEvent::BackgroundWork(_)
            | DriverEvent::RuntimeEventCursorAdvanced(_)
            | DriverEvent::PromptSuggestionUpdated { .. }
            | DriverEvent::PlanUsageUpdated(_)
            | DriverEvent::LaunchManifest(_)
            | DriverEvent::PromptInjected(_)
            | DriverEvent::RakuToolsUpdated(_)
            | DriverEvent::ContextBreakdownUpdated(_)
            | DriverEvent::ContextBreakdownFailed(_)
    )
}

/// How long the provider has been quiet, once that is worth mentioning.
/// `None` while the silence has a cause already on screen: the turn waits on
/// the user or on background work, or a tool, subagent, compaction, or
/// request retry is still running.
pub(super) fn quiet_turn_seconds(session: &AgentSession, silence: Duration) -> Option<u64> {
    // The clock comes first: a streaming turn never gets to the scan below.
    if silence < QUIET_TURN_NOTICE_AFTER || session.status != SessionStatus::Working {
        return None;
    }
    let turn_id = session.active_turn_id()?;
    let explained = session.active_compaction.is_some()
        || session
            .transcript_blocks
            .iter()
            .rev()
            .take_while(|block| block.turn_id == Some(turn_id))
            .flat_map(|block| &block.activities)
            .any(|activity| {
                // Open reasoning is the model's own silence, and a task list
                // stays open for the whole turn.
                !activity.complete
                    && !matches!(activity.kind, ActivityKind::Reasoning | ActivityKind::Plan)
            });
    (!explained).then_some(silence.as_secs())
}

impl SessionRuntime {
    /// Restart the quiet clock: the provider was just handed something to act
    /// on, so the time it spent waiting for that is not its silence.
    pub(super) fn expect_provider_response(&mut self) {
        self.last_response_at = Instant::now();
    }
}

impl Raku {
    /// "No response from Antigravity for 3m", while that is true of
    /// `session`'s running turn.
    pub(super) fn quiet_turn_notice(&self, session: &AgentSession) -> Option<String> {
        let runtime = self.runtimes.get(&session.id)?;
        if !runtime.pending_approvals.is_empty()
            || runtime
                .pending_user_input
                .as_ref()
                .is_some_and(|pending| pending.delivery.is_blocking())
        {
            return None;
        }
        let seconds = quiet_turn_seconds(session, runtime.last_response_at.elapsed())?;
        Some(tr!(
            "transcript.no_response",
            provider = session.provider.display_name(),
            // Whole minutes: the turn's own clock beside it ticks already.
            duration = format_working_elapsed(seconds - seconds % 60)
        ))
    }
}

/// The notice beside a running turn's clock.
pub(super) fn quiet_turn_label(notice: String, theme: &Theme) -> Div {
    div()
        .flex_none()
        .text_color(theme.text_secondary)
        .child(SharedString::from(format!("· {notice}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BackgroundWorkEvent, TurnStatus};

    const QUIET: Duration = Duration::from_secs(200);

    fn working() -> AgentSession {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Antigravity);
        session.begin_turn("go");
        session.status = SessionStatus::Working;
        session
    }

    fn push(session: &mut AgentSession, kind: ActivityKind, complete: bool) {
        session.transcript_blocks.push(TranscriptBlock {
            after_message: session.messages.len(),
            turn_id: session.active_turn_id(),
            activities: vec![ActivityItem::new(None, kind, "step", None, complete)],
        });
    }

    #[test]
    fn a_silent_turn_is_reported_only_past_the_threshold() {
        let session = working();
        assert_eq!(
            quiet_turn_seconds(&session, QUIET_TURN_NOTICE_AFTER - Duration::from_secs(1)),
            None
        );
        assert_eq!(quiet_turn_seconds(&session, QUIET), Some(200));
    }

    #[test]
    fn only_a_working_turn_can_be_quiet() {
        let mut session = working();
        for status in [
            SessionStatus::Connecting,
            SessionStatus::Waiting,
            SessionStatus::Background,
            SessionStatus::Idle,
        ] {
            session.status = status;
            assert_eq!(quiet_turn_seconds(&session, QUIET), None, "{status:?}");
        }
        session.status = SessionStatus::Working;
        session.finish_active_turn(TurnStatus::Completed);
        assert_eq!(quiet_turn_seconds(&session, QUIET), None);
    }

    #[test]
    fn running_work_explains_the_silence_and_finished_work_does_not() {
        for kind in [
            ActivityKind::Command,
            ActivityKind::Tool,
            ActivityKind::Notice,
        ] {
            let mut session = working();
            push(&mut session, kind, false);
            // A later finished step does not hide one still running.
            push(&mut session, ActivityKind::FileRead, true);
            assert_eq!(quiet_turn_seconds(&session, QUIET), None, "{kind:?}");

            let mut session = working();
            push(&mut session, kind, true);
            assert_eq!(quiet_turn_seconds(&session, QUIET), Some(200), "{kind:?}");
        }
        for kind in [ActivityKind::Reasoning, ActivityKind::Plan] {
            let mut session = working();
            push(&mut session, kind, false);
            assert_eq!(quiet_turn_seconds(&session, QUIET), Some(200), "{kind:?}");
        }
    }

    #[test]
    fn work_left_open_by_an_earlier_turn_does_not_count() {
        let mut session = working();
        push(&mut session, ActivityKind::Command, false);
        session.finish_active_turn(TurnStatus::Interrupted);
        session.transcript_blocks[0].activities[0].complete = false;
        session.begin_turn("again");
        session.status = SessionStatus::Working;
        assert_eq!(quiet_turn_seconds(&session, QUIET), Some(200));
    }

    #[test]
    fn events_raku_produces_do_not_count_as_a_response() {
        assert!(is_provider_response(&DriverEvent::TextDelta("hi".into())));
        assert!(is_provider_response(&DriverEvent::TurnStarted));
        assert!(!is_provider_response(&DriverEvent::BackgroundWork(
            BackgroundWorkEvent::ReconcileLive { items: Vec::new() }
        )));
        assert!(!is_provider_response(&DriverEvent::ContextBreakdownFailed(
            "no".into()
        )));
    }
}
