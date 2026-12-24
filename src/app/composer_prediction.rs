//! Post-turn, empty-composer next-prompt ghost predictions.
//!
//! Ownership split: providers and the daemon own generation and cancellation;
//! the desktop owns eligibility, acceptance, dismissal, and presentation.
//! Predictions live only in memory on [`SessionRuntime`] and are never
//! persisted or replayed.

use gpui::{App, Context, KeyBinding, actions};
use raku_protocol::capabilities::ComposerPredictionSupport;

use super::*;

actions!(composer_prediction, [AcceptPrediction, DismissPrediction]);

const PREDICTION_CONTEXT: &str = "ComposerPrediction > TextInput";

/// Bind prediction keys. Must run after [`crate::input::init`] and
/// [`super::init_composer_history`]. `Enter` is deliberately unbound.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", AcceptPrediction, Some(PREDICTION_CONTEXT)),
        KeyBinding::new("right", AcceptPrediction, Some(PREDICTION_CONTEXT)),
        KeyBinding::new("escape", DismissPrediction, Some(PREDICTION_CONTEXT)),
    ]);
}

/// Runtime-only prediction state for the latest cleanly settled turn.
#[derive(Clone, Debug)]
pub(super) struct ComposerPredictionState {
    pub completion_token: u64,
    pub text: Option<String>,
    /// Set once accepted, dismissed, edited, or suppressed by a `follow-up`
    /// card so undo, clearing a draft, or dismissing the card never resurrects
    /// the ghost text.
    pub consumed: bool,
    /// Ensures a demand-driven Codex sample is issued at most once per token.
    pub sample_requested: bool,
}

impl ComposerPredictionState {
    pub(super) fn new(completion_token: u64, suppressed_by_follow_up: bool) -> Self {
        Self {
            completion_token,
            text: None,
            consumed: suppressed_by_follow_up,
            sample_requested: false,
        }
    }
}

/// Build the single composite `KeyContext` for the composer card.
/// In pinned GPUI `94515a4`, repeated `.key_context(...)` calls overwrite
/// rather than stack, so eligible combinations must be encoded together.
pub(super) fn composer_card_key_context(
    autocomplete_actionable: bool,
    autocomplete_loading: bool,
    history_available: bool,
    prediction_available: bool,
) -> Option<&'static str> {
    if autocomplete_actionable {
        Some("ComposerAutocomplete")
    } else if autocomplete_loading {
        Some("ComposerAutocompleteLoading")
    } else if history_available && prediction_available {
        Some("ComposerHistory ComposerPrediction")
    } else if history_available {
        Some("ComposerHistory")
    } else if prediction_available {
        Some("ComposerPrediction")
    } else {
        None
    }
}

impl Raku {
    /// Whether `session_id` has a settled assistant reply ending with a
    /// `follow-up` (or `followup`) fence, even if unclosed or later dismissed.
    pub(super) fn latest_assistant_has_follow_up(&self, session_id: Uuid) -> bool {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| {
                session
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == MessageRole::Assistant)
            })
            .is_some_and(|message| {
                super::follow_up::split_follow_up(message.visible_content())
                    .1
                    .is_some()
            })
    }

    /// Check all desktop-owned eligibility preconditions shared by rendering,
    /// `AcceptPrediction`, `DismissPrediction`, and demand-driven Codex
    /// sampling.
    fn session_eligible_for_prediction(
        &self,
        session_id: Uuid,
        cx: &App,
    ) -> Option<ComposerPredictionSupport> {
        if !self.state.composer_predictions_enabled {
            return None;
        }
        if self.state.selected_session != Some(session_id) {
            return None;
        }
        let session = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)?;
        let support = session.provider.capabilities().composer_prediction;
        if support == ComposerPredictionSupport::None {
            return None;
        }
        if session.is_group()
            || session.is_busy()
            || !session.queued_messages.is_empty()
            || self.submission_preparations.contains(&session_id)
            || self.response_fork_preparations.contains_key(&session_id)
            || self.pending_plans.contains_key(&session_id)
        {
            return None;
        }
        let runtime = self.runtimes.get(&session_id)?;
        if !runtime.pending_approvals.is_empty() || runtime.pending_user_input.is_some() {
            return None;
        }
        if self.composer_history_position(cx).is_some()
            || !self.composer.read(cx).content(cx).is_empty()
            || self.composer.read(cx).has_marked_text(cx)
            || !self.composer_attachments.is_empty()
            || self.session_link_import_pending()
        {
            return None;
        }
        if session
            .messages
            .len()
            .checked_sub(1)
            .is_some_and(|index| self.pending_follow_up(index).is_some())
        {
            return None;
        }
        Some(support)
    }

    /// Returns `(completion_token, text)` when a ghost prediction is eligible
    /// for display or action dispatch right now. Callers pass whether any
    /// autocomplete popup (including loading state) is currently open.
    pub(super) fn active_composer_prediction(
        &self,
        autocomplete_open: bool,
        cx: &App,
    ) -> Option<(u64, &str)> {
        if autocomplete_open {
            return None;
        }
        let session_id = self.state.selected_session?;
        self.session_eligible_for_prediction(session_id, cx)?;
        let pred = self
            .runtimes
            .get(&session_id)?
            .composer_prediction
            .as_ref()?;
        if pred.consumed {
            return None;
        }
        let text = pred.text.as_deref().filter(|text| !text.is_empty())?;
        Some((pred.completion_token, text))
    }

    /// Returns whether an autocomplete popup (actionable or loading) is open.
    fn composer_autocomplete_is_open(&self) -> bool {
        self.composer_autocomplete.is_open()
    }

    /// Accept the currently eligible prediction into the composer without
    /// sending. Uses `replace_range(0..0, ...)` to preserve undo history.
    pub(super) fn accept_composer_prediction(&mut self, cx: &mut Context<Self>) {
        let autocomplete_open = self.composer_autocomplete_is_open();
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let Some((token, text)) = self
            .active_composer_prediction(autocomplete_open, cx)
            .map(|(token, text)| (token, text.to_owned()))
        else {
            return;
        };
        if let Some(runtime) = self.runtimes.get_mut(&session_id)
            && let Some(pred) = runtime.composer_prediction.as_mut()
            && pred.completion_token == token
        {
            pred.consumed = true;
            pred.text = None;
        }
        self.composer.update(cx, |input, cx| {
            input.set_prediction(None, cx);
            input.replace_range(0..0, &text, cx);
        });
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }

    /// Dismiss the currently eligible prediction and cancel any in-flight
    /// demand-driven sample for that token.
    pub(super) fn dismiss_composer_prediction(&mut self, cx: &mut Context<Self>) {
        let autocomplete_open = self.composer_autocomplete_is_open();
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let Some((token, _)) = self.active_composer_prediction(autocomplete_open, cx) else {
            return;
        };
        if let Some(runtime) = self.runtimes.get_mut(&session_id)
            && let Some(pred) = runtime.composer_prediction.as_mut()
            && pred.completion_token == token
        {
            pred.consumed = true;
            pred.text = None;
            runtime.driver.cancel_prompt_suggestion(token);
        }
        self.composer
            .update(cx, |input, cx| input.set_prediction(None, cx));
        cx.notify();
    }

    /// Permanently consume the selected session's active prediction token
    /// (called on first real edit, submission, rollback, fork, etc.) and cancel
    /// any in-flight Codex sample for it.
    pub(super) fn invalidate_composer_prediction(
        &mut self,
        session_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        let mut cleared = false;
        if let Some(runtime) = self.runtimes.get_mut(&session_id)
            && let Some(pred) = runtime.composer_prediction.as_mut()
            && !pred.consumed
        {
            pred.consumed = true;
            pred.text = None;
            runtime
                .driver
                .cancel_prompt_suggestion(pred.completion_token);
            cleared = true;
        }
        if cleared && self.state.selected_session == Some(session_id) {
            self.composer
                .update(cx, |input, cx| input.set_prediction(None, cx));
        }
    }

    /// After the event pump drains completions and queue transitions, trigger
    /// demand-driven Codex `thread/sample` if the selected foreground session
    /// just settled cleanly and satisfies all eligibility gates.
    pub(super) fn maybe_request_prompt_suggestion(&mut self, session_id: Uuid, cx: &App) {
        if self.composer_autocomplete_is_open() {
            return;
        }
        if self.session_eligible_for_prediction(session_id, cx)
            != Some(ComposerPredictionSupport::NativeSample)
        {
            return;
        }
        let Some(runtime) = self.runtimes.get_mut(&session_id) else {
            return;
        };
        let Some(pred) = runtime.composer_prediction.as_mut() else {
            return;
        };
        if pred.consumed || pred.sample_requested {
            return;
        }
        pred.sample_requested = true;
        let token = pred.completion_token;
        runtime.driver.request_prompt_suggestion(token);
    }

    /// Toggle `composer_predictions_enabled`. Disabling immediately hides any
    /// displayed ghost text and cancels in-flight Codex samples without
    /// restarting running Claude processes.
    pub(super) fn set_composer_predictions_enabled(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.state.composer_predictions_enabled == enabled {
            return;
        }
        self.state.composer_predictions_enabled = enabled;
        if !enabled {
            for runtime in self.runtimes.values_mut() {
                if let Some(pred) = runtime.composer_prediction.as_mut()
                    && !pred.consumed
                {
                    pred.consumed = true;
                    pred.text = None;
                    runtime
                        .driver
                        .cancel_prompt_suggestion(pred.completion_token);
                }
            }
            self.composer
                .update(cx, |input, cx| input.set_prediction(None, cx));
        }
        self.save();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use gpui::{
        AppContext, Context, InteractiveElement, IntoElement, ParentElement, Render,
        TestAppContext, Window, div,
    };

    use super::{
        AcceptPrediction, ComposerPredictionState, DismissPrediction, composer_card_key_context,
        init,
    };
    use crate::app::composer_history::{HistoryNext, HistoryPrevious};
    use crate::app::follow_up::split_follow_up;
    use crate::input::ComposerInput;
    use crate::ui::menu::{ConfirmEntry, DismissMenu, SelectNextEntry, SelectPreviousEntry};

    #[test]
    fn composite_key_context_preserves_history_and_prediction_precedence() {
        assert_eq!(
            composer_card_key_context(true, false, true, true),
            Some("ComposerAutocomplete")
        );
        assert_eq!(
            composer_card_key_context(false, true, true, true),
            Some("ComposerAutocompleteLoading")
        );
        assert_eq!(
            composer_card_key_context(false, false, true, true),
            Some("ComposerHistory ComposerPrediction")
        );
        assert_eq!(
            composer_card_key_context(false, false, true, false),
            Some("ComposerHistory")
        );
        assert_eq!(
            composer_card_key_context(false, false, false, true),
            Some("ComposerPrediction")
        );
        assert_eq!(composer_card_key_context(false, false, false, false), None);
    }

    #[gpui::test]
    fn composer_prediction_key_dispatch_coexists_with_history_and_autocomplete(
        cx: &mut TestAppContext,
    ) {
        struct Harness {
            composer: gpui::Entity<ComposerInput>,
            card_context: Option<&'static str>,
            events: Vec<&'static str>,
        }

        impl Render for Harness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mut card = div();
                if let Some(context) = self.card_context {
                    card = card.key_context(context);
                }
                div()
                    .key_context("Raku")
                    .on_action(cx.listener(|this, _: &crate::CancelTurn, _, _| {
                        this.events.push("cancel-turn");
                    }))
                    .child(
                        card.on_action(cx.listener(|this, _: &AcceptPrediction, _, _| {
                            this.events.push("accept-prediction");
                        }))
                        .on_action(cx.listener(|this, _: &DismissPrediction, _, _| {
                            this.events.push("dismiss-prediction");
                        }))
                        .on_action(cx.listener(|this, _: &HistoryPrevious, _, _| {
                            this.events.push("history-prev");
                        }))
                        .on_action(cx.listener(|this, _: &HistoryNext, _, _| {
                            this.events.push("history-next");
                        }))
                        .on_action(cx.listener(|this, _: &SelectNextEntry, _, _| {
                            this.events.push("ac-next");
                        }))
                        .on_action(cx.listener(|this, _: &SelectPreviousEntry, _, _| {
                            this.events.push("ac-prev");
                        }))
                        .on_action(cx.listener(|this, _: &ConfirmEntry, _, _| {
                            this.events.push("ac-confirm");
                        }))
                        .on_action(cx.listener(|this, _: &DismissMenu, _, _| {
                            this.events.push("ac-dismiss");
                        }))
                        .child(self.composer.clone()),
                    )
            }
        }

        cx.update(|cx| {
            crate::input::init(cx);
            crate::app::autocomplete::init(cx);
            crate::app::composer_history::init(cx);
            init(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                "escape",
                crate::CancelTurn,
                Some("Raku"),
            )]);
        });

        let (harness, cx) = cx.add_window_view(|window, cx| Harness {
            composer: cx.new(|cx| ComposerInput::new(window, cx)),
            card_context: composer_card_key_context(false, false, true, true),
            events: Vec::new(),
        });
        let focus = cx.read_entity(&harness, |harness, cx| harness.composer.read(cx).focus());
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.run_until_parked();

        // Simultaneous ComposerHistory + ComposerPrediction:
        // arrows/ctrl-p/ctrl-n hit history; tab/right accept; escape dismisses;
        // enter and shift-tab do NOT accept or dismiss predictions.
        cx.simulate_keystrokes("up down ctrl-p ctrl-n tab right escape enter shift-tab");
        assert_eq!(
            cx.read_entity(&harness, |harness, _| harness.events.clone()),
            [
                "history-prev",
                "history-next",
                "history-prev",
                "history-next",
                "accept-prediction",
                "accept-prediction",
                "dismiss-prediction",
            ]
        );

        // Autocomplete loading takes priority over prediction for Escape and suppresses Tab.
        harness.update(cx, |harness, cx| {
            harness.card_context = composer_card_key_context(false, true, true, true);
            harness.events.clear();
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab escape");
        assert_eq!(
            cx.read_entity(&harness, |harness, _| harness.events.clone()),
            ["ac-dismiss"]
        );

        // Actionable autocomplete takes Tab, Enter, and Escape.
        harness.update(cx, |harness, cx| {
            harness.card_context = composer_card_key_context(true, false, true, true);
            harness.events.clear();
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab enter escape");
        assert_eq!(
            cx.read_entity(&harness, |harness, _| harness.events.clone()),
            ["ac-confirm", "ac-confirm", "ac-dismiss"]
        );
    }

    #[gpui::test]
    fn prediction_one_shot_undo_and_follow_up_suppression(cx: &mut TestAppContext) {
        // Both `follow-up` and `followup` fences (including unclosed) suppress permanently.
        for reply in [
            "Done.\n```follow-up\nRun tests?\n- Yes\n- No\n```",
            "Done.\n```followup\nRun tests?\n- Yes\n```",
            "Done.\n```follow-up\nRun tests?\n- Yes",
        ] {
            let suppressed = split_follow_up(reply).1.is_some();
            assert!(suppressed, "expected follow-up detection for {reply:?}");
            let mut state = ComposerPredictionState::new(1, suppressed);
            // Late suggestion for the suppressed token stays consumed.
            if !state.consumed {
                state.text = Some("should not appear".into());
            }
            assert!(state.consumed);
            assert!(state.text.is_none());
        }

        // One-shot acceptance via replace_range followed by Cmd-Z undo never resurrects ghost.
        cx.update(crate::input::init);
        let (composer, cx) = cx.add_window_view(|window, cx| ComposerInput::new(window, cx));
        let focus = cx.read_entity(&composer, |composer, _| composer.focus());
        cx.update(|window, cx| window.focus(&focus, cx));

        let mut state = ComposerPredictionState::new(2, false);
        state.text = Some("run the tests".into());
        let accepted = state.text.take().unwrap();
        state.consumed = true;
        composer.update(cx, |composer, cx| {
            composer.set_prediction(None, cx);
            composer.replace_range(0..0, &accepted, cx);
        });
        cx.run_until_parked();
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "run the tests");
        });

        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "");
        });
        assert!(state.consumed);
        assert!(state.text.is_none());
    }
}
