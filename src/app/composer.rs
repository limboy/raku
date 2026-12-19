use super::composer_history::{HistoryNext, HistoryPrevious};
use super::composer_prediction::{
    AcceptPrediction, DismissPrediction, composer_card_key_context,
};
use super::*;

use crate::ui::ActivationExt as _;
use crate::ui::image::fixed_height_image;
use anyhow::Context as _;
use base64::Engine as _;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ComposerSubmitAction {
    Send,
    Preparing,
    Stop,
}

pub(super) fn composer_submit_action(busy: bool, preparing: bool) -> ComposerSubmitAction {
    if preparing {
        ComposerSubmitAction::Preparing
    } else if busy {
        ComposerSubmitAction::Stop
    } else {
        ComposerSubmitAction::Send
    }
}

pub(super) fn composer_card(focus: FocusHandle, transcript: &FocusHandle) -> Div {
    div()
        // Give a background click a home before the field blurs. Otherwise
        // Raku's focus-lost fallback puts the caret straight back. A clicked
        // control can still take focus in the bubble pass.
        .on_mouse_down_out({
            let field = focus.clone();
            let transcript = transcript.clone();
            move |event, window, cx| {
                if event.button == MouseButton::Left && field.is_focused(window) {
                    window.focus(&transcript, cx);
                }
            }
        })
        // Padding, attachment chips and toolbar gaps count as part of the field.
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            if !window.default_prevented() {
                window.focus(&focus, cx);
                window.prevent_default();
            }
        })
}

impl Raku {
    // ── Permission ─────────────────────────────────────────────────────────

    pub(super) fn render_permission(&self, cx: &mut Context<Self>) -> Option<Div> {
        let selected = self.state.selected_session?;
        let selected_runtime = self.selected_runtime();
        if let Some(input) = selected_runtime.and_then(|runtime| runtime.pending_user_input.clone())
        {
            return Some(self.render_user_input(input, cx));
        }
        // The selected session's own requests and those of the subagents or
        // members working for it, oldest first.
        let queue = self.pending_approvals(selected);
        let Some(&target) = queue.first() else {
            return selected_runtime.and_then(|_| self.render_pending_plan(cx));
        };
        let total_approvals: usize = queue
            .iter()
            .filter_map(|id| self.runtimes.get(id))
            .map(|r| r.pending_approvals.len())
            .sum();
        let approval = self.runtimes.get(&target)?.pending_approvals.front()?.clone();
        let requester = (target != selected)
            .then(|| self.approval_requester_name(target))
            .flatten();
        let theme = Theme::current(cx);

        let mut buttons = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .mt(px(10.0));
        let (title, detail, escape_handler): (
            String,
            String,
            Box<dyn Fn(&mut Self, &mut Context<Self>)>,
        ) = match approval.kind {
            PendingApprovalKind::Provider(permission) => {
                let request_id = permission.request_id.clone();
                let deny_option = permission
                    .options
                    .iter()
                    .find(|option| !option.allow)
                    .map(|option| option.id.clone());
                for option in &permission.options {
                    let request_id = request_id.clone();
                    let option_id = option.id.clone();
                    let allow = option.allow;
                    let focus = self.transcript_control_focus(
                        format!("permission-{}-{}", permission.request_id, option.id),
                        cx,
                    );
                    buttons = buttons.child(
                        div()
                            .id(SharedString::from(format!(
                                "permission-{}-{}",
                                permission.request_id, option.id
                            )))
                            .track_focus(&focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .focus_visible(|style| style.border_color(theme.accent))
                            .h(px(28.0))
                            .px(px(13.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .cursor_default()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(allow, |element| {
                                element
                                    .border_1()
                                    .border_color(theme.inverse)
                                    .bg(theme.inverse)
                                    .text_color(theme.on_inverse)
                                    .hover(|element| element.opacity(0.9))
                            })
                            .when(!allow, |element| {
                                element
                                    .border_1()
                                    .border_color(theme.border_strong)
                                    .text_color(theme.text_secondary)
                                    .hover(|element| {
                                        element.bg(theme.overlay).text_color(theme.text)
                                    })
                            })
                            .active(|element| element.opacity(0.8))
                            .child(SharedString::from(option.label.clone()))
                            .on_activation(cx, move |this, _, cx| {
                                this.respond_permission(
                                    target,
                                    request_id.clone(),
                                    option_id.clone(),
                                    cx,
                                );
                            }),
                    );
                }
                let esc_req = request_id;
                let esc: Box<dyn Fn(&mut Self, &mut Context<Self>)> = Box::new(move |this, cx| {
                    if let Some(deny) = deny_option.clone() {
                        this.respond_permission(target, esc_req.clone(), deny, cx);
                    }
                });
                (permission.title, permission.detail, esc)
            }
            PendingApprovalKind::HostTool(host) => {
                let mut choices = vec![(
                    "allow-once",
                    tr!("permission.allow_once"),
                    HostToolApprovalDecision::AllowOnce,
                    true,
                )];
                if host.offer_allow_origin && host.origin.is_some() {
                    choices.push((
                        "allow-origin",
                        tr!("permission.allow_origin_for_task"),
                        HostToolApprovalDecision::AllowOriginForTask,
                        false,
                    ));
                }
                choices.push((
                    "deny",
                    tr!("permission.deny"),
                    HostToolApprovalDecision::Deny,
                    false,
                ));
                for (slug, label, decision, primary) in choices {
                    let approval_id = host.approval_id.clone();
                    let focus = self.transcript_control_focus(
                        format!("permission-{}-{}", host.approval_id, slug),
                        cx,
                    );
                    buttons = buttons.child(
                        div()
                            .id(SharedString::from(format!(
                                "permission-{}-{}",
                                host.approval_id, slug
                            )))
                            .track_focus(&focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .focus_visible(|style| style.border_color(theme.accent))
                            .h(px(28.0))
                            .px(px(13.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .cursor_default()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(primary, |element| {
                                element
                                    .border_1()
                                    .border_color(theme.inverse)
                                    .bg(theme.inverse)
                                    .text_color(theme.on_inverse)
                                    .hover(|element| element.opacity(0.9))
                            })
                            .when(!primary, |element| {
                                element
                                    .border_1()
                                    .border_color(theme.border_strong)
                                    .text_color(theme.text_secondary)
                                    .hover(|element| {
                                        element.bg(theme.overlay).text_color(theme.text)
                                    })
                            })
                            .active(|element| element.opacity(0.8))
                            .child(SharedString::from(label))
                            .on_activation(cx, move |this, _, cx| {
                                this.respond_host_tool_approval(target, &approval_id, decision, cx);
                            }),
                    );
                }
                let esc_id = host.approval_id.clone();
                let esc: Box<dyn Fn(&mut Self, &mut Context<Self>)> = Box::new(move |this, cx| {
                    this.respond_host_tool_approval(
                        target,
                        &esc_id,
                        HostToolApprovalDecision::Deny,
                        cx,
                    );
                });
                (host.title, host.detail, esc)
            }
        };
        let requester_row = requester.map(|name| {
            let icon_path = if self.group_of_member(target).is_some() {
                "icons/ant/users.svg"
            } else {
                "icons/bot.svg"
            };
            div()
                .mb(px(6.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(sp(14.0))
                .text_color(theme.text_secondary)
                .child(icon(icon_path, 12.0, theme.text_tertiary))
                .child(tr!("permission.requested_by", name = name))
        });
        let position = (total_approvals > 1).then(|| {
            div()
                .flex_none()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_tertiary)
                .child(tr!("permission.queue_position", count = total_approvals))
        });
        Some(
            div().px(px(20.0)).pb(px(8.0)).child(
                div()
                    .id("permission-card")
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .p(px(12.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.raised)
                    .shadow_md()
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape"
                            && !event.keystroke.modifiers.modified()
                        {
                            escape_handler(this, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .children(requester_row)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(icon("icons/alert.svg", 13.0, theme.warning))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(SharedString::from(title)),
                            )
                            .children(position),
                    )
                    .child(
                        div()
                            .id("permission-detail")
                            .mt(px(8.0))
                            .max_h(px(92.0))
                            .overflow_y_scroll()
                            .p(px(8.0))
                            .rounded(px(7.0))
                            .bg(theme.inset)
                            .font_family(self.fonts.code.clone())
                            .text_size(sp(12.5))
                            .line_height(sp(16.0))
                            .text_color(theme.text_secondary)
                            .whitespace_normal()
                            .child(SharedString::from(detail)),
                    )
                    .child(buttons),
            ),
        )
    }

    /// Approval for a plan proposed in plan mode. The plan itself is already
    /// in the transcript; this only carries the decision. Revising is simply
    /// replying in the composer.
    fn render_pending_plan(&self, cx: &mut Context<Self>) -> Option<Div> {
        let session = self.selected_session()?;
        self.pending_plans.get(&session.id)?;
        let theme = Theme::current(cx);
        let focus = self.transcript_control_focus(format!("plan-implement-{}", session.id), cx);
        let implement = div()
            .id("plan-implement")
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .h(px(28.0))
            .px(px(13.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(theme.inverse)
            .flex()
            .items_center()
            .cursor_default()
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .font_weight(DEFAULT_FONT_WEIGHT)
            .bg(theme.inverse)
            .text_color(theme.on_inverse)
            .hover(|button| button.opacity(0.9))
            .active(|button| button.opacity(0.8))
            .focus_visible(|button| button.border_color(theme.accent))
            .child(tr!("plan.implement"))
            .on_click(cx.listener(|this, _, _, cx| this.implement_plan(cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.implement_plan(cx);
                    cx.stop_propagation();
                }
            }));
        Some(
            div().flex_none().px(px(20.0)).pb(px(8.0)).child(
                div()
                    .id("plan-approval")
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .p(px(12.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.raised)
                    .shadow_md()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(icon("icons/list.svg", 13.0, theme.accent))
                                    .child(
                                        div()
                                            .text_size(sp(SMALL_UI_FONT_SIZE))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child(tr!("plan.ready")),
                                    ),
                            )
                            .child(
                                div()
                                    .mt(px(4.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(16.0))
                                    .text_color(theme.text_secondary)
                                    .whitespace_normal()
                                    .child(tr!(
                                        "plan.ready_detail",
                                        mode = session.runtime_mode.label()
                                    )),
                            ),
                    )
                    .child(implement),
            ),
        )
    }

    fn render_user_input(&self, pending: PendingUserInput, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let Some(question) = pending.current_question().cloned() else {
            return div();
        };
        let selected = pending
            .selections
            .get(&question.id)
            .cloned()
            .unwrap_or_default();
        let has_custom = pending
            .custom_answers
            .get(&question.id)
            .is_some_and(|answer| !answer.trim().is_empty());
        let can_continue = pending.can_advance();
        let is_last = pending.question_index + 1 == pending.questions.len();
        let request_id = pending.request_id.clone();
        let question_index = pending.question_index;
        let mut options = div().mt(px(9.0)).flex().flex_col().gap(px(4.0));
        for (index, option) in question.options.iter().enumerate() {
            let is_selected = selected.iter().any(|answer| answer == &option.label);
            let click_label = option.label.clone();
            let key_label = option.label.clone();
            let focus = self.transcript_control_focus(
                format!("user-input-{request_id}-{question_index}-option-{index}"),
                cx,
            );
            options = options.child(
                div()
                    .id(SharedString::from(format!(
                        "user-input-{request_id}-{question_index}-option-{index}"
                    )))
                    .track_focus(&focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .min_h(px(36.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if is_selected {
                        theme.accent.opacity(0.34)
                    } else {
                        theme.border.opacity(0.0)
                    })
                    .bg(if is_selected {
                        theme.accent.opacity(0.08)
                    } else {
                        theme.overlay
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .cursor_default()
                    .focus_visible(|style| style.border_color(theme.accent))
                    .when(!is_selected, |row| {
                        row.hover(|style| style.border_color(theme.border).bg(theme.overlay_strong))
                    })
                    .active(|style| style.opacity(0.85))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(SharedString::from(option.label.clone())),
                            )
                            .children(option.description.as_ref().map(|description| {
                                div()
                                    .mt(px(1.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(15.0))
                                    .text_color(theme.text_secondary)
                                    .whitespace_normal()
                                    .child(SharedString::from(description.clone()))
                            })),
                    )
                    .when(is_selected, |row| {
                        row.child(icon("icons/check.svg", 12.0, theme.accent))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_user_input_option(click_label.clone(), cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.select_user_input_option(key_label.clone(), cx);
                            cx.stop_propagation();
                        }
                    })),
            );
        }

        let next_focus = self.transcript_control_focus(
            format!("user-input-{request_id}-{question_index}-continue"),
            cx,
        );
        let back = (question_index > 0).then(|| {
            let focus = self.transcript_control_focus(
                format!("user-input-{request_id}-{question_index}-back"),
                cx,
            );
            div()
                .id(SharedString::from(format!(
                    "user-input-{request_id}-{question_index}-back"
                )))
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                .h(px(26.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_tertiary)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .hover(|style| style.bg(theme.overlay).text_color(theme.text_secondary))
                .active(|style| style.opacity(0.8))
                .child(tr!("user_input.back"))
                .on_click(cx.listener(|this, _, _, cx| this.previous_user_input(cx)))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.previous_user_input(cx);
                        cx.stop_propagation();
                    }
                }))
        });
        // Async questions and cancellable extension dialogs can be dismissed
        // without aborting the turn; other blocking questions are only left by
        // answering or stopping.
        let dismiss = pending.delivery.is_dismissible().then(|| {
            let focus =
                self.transcript_control_focus(format!("user-input-{request_id}-dismiss"), cx);
            div()
                .id(SharedString::from(format!(
                    "user-input-{request_id}-dismiss"
                )))
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                .h(px(26.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_tertiary)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .hover(|style| style.bg(theme.overlay).text_color(theme.text_secondary))
                .active(|style| style.opacity(0.8))
                .child(tr!("user_input.dismiss"))
                .on_click(cx.listener(|this, _, _, cx| this.dismiss_user_input(cx)))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.dismiss_user_input(cx);
                        cx.stop_propagation();
                    }
                }))
        });
        let continue_button = div()
            .id(SharedString::from(format!(
                "user-input-{request_id}-{question_index}-continue"
            )))
            .track_focus(&next_focus)
            .tab_index(0)
            .tab_stop(can_continue)
            .h(px(26.0))
            .px(px(10.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .cursor_default()
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .font_weight(FontWeight::SEMIBOLD)
            .bg(if can_continue {
                theme.inverse
            } else {
                theme.overlay
            })
            .text_color(if can_continue {
                theme.on_inverse
            } else {
                theme.text_ghost
            })
            .when(can_continue, |button| {
                button
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .hover(|style| style.opacity(0.9))
                    .active(|style| style.opacity(0.8))
                    .on_click(cx.listener(|this, _, _, cx| this.advance_user_input(cx)))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.advance_user_input(cx);
                            cx.stop_propagation();
                        }
                    }))
            })
            .child(if is_last {
                tr!("user_input.submit")
            } else {
                tr!("user_input.next")
            });

        let progress = (pending.questions.len() > 1).then(|| {
            div()
                .h(px(18.0))
                .px(px(6.0))
                .rounded(px(5.0))
                .bg(theme.overlay)
                .flex()
                .items_center()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_tertiary)
                .child(tr!(
                    "user_input.progress",
                    current = question_index + 1,
                    total = pending.questions.len()
                ))
        });

        div().flex_none().px(px(20.0)).pb(px(8.0)).child(
            div()
                .id(SharedString::from(format!("user-input-{request_id}")))
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .mx_auto()
                .px(px(14.0))
                .pt(px(12.0))
                .pb(px(10.0))
                .rounded(px(13.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.composer)
                .tab_index(0)
                .tab_group()
                .tab_stop(false)
                .when(pending.delivery.is_dismissible(), |sheet| {
                    sheet.on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            this.dismiss_user_input(cx);
                            cx.stop_propagation();
                        }
                    }))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_tertiary)
                                .child(SharedString::from(question.header.clone())),
                        )
                        .children(question.optional.then(|| {
                            div()
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .text_color(theme.text_tertiary)
                                .child(tr!("user_input.optional"))
                        }))
                        .children(question.secret.then(|| {
                            div()
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .text_color(theme.text_tertiary)
                                .child(tr!("user_input.secret"))
                        }))
                        .children(progress),
                )
                .child(
                    div()
                        .mt(px(5.0))
                        .text_size(sp(13.0))
                        .line_height(sp(18.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .whitespace_normal()
                        .child(SharedString::from(question.question.clone())),
                )
                .children(question.external_url.as_ref().map(|url| {
                    let target = url.clone();
                    let focus = self.transcript_control_focus(
                        format!("user-input-{request_id}-{question_index}-external-url"),
                        cx,
                    );
                    div()
                        .id(SharedString::from(format!(
                            "user-input-{request_id}-{question_index}-external-url"
                        )))
                        .track_focus(&focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .mt(px(6.0))
                        .min_h(px(28.0))
                        .px(px(6.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .focus_visible(|style| style.border_color(theme.accent))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.accent)
                        .hover(|style| style.bg(theme.overlay))
                        .tooltip(Tooltip::text(url.clone()))
                        .child(icon("icons/external-link.svg", 12.0, theme.accent))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(url.clone())),
                        )
                        .on_activation(cx, move |_, _, cx| cx.open_url(&target))
                }))
                .children((!question.options.is_empty()).then_some(options))
                .children(
                    (!question.fixed_options || question.options.is_empty()).then(|| {
                        div()
                            .mt(px(if question.options.is_empty() {
                                9.0
                            } else {
                                4.0
                            }))
                            .min_h(px(34.0))
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(if has_custom {
                                theme.accent.opacity(0.34)
                            } else {
                                theme.border.opacity(0.0)
                            })
                            .bg(if has_custom {
                                theme.accent.opacity(0.06)
                            } else {
                                theme.overlay
                            })
                            .flex()
                            .items_start()
                            .gap(px(7.0))
                            .child(div().h(sp(22.0)).flex().items_center().child(icon(
                                "icons/pencil.svg",
                                11.0,
                                if has_custom {
                                    theme.accent
                                } else {
                                    theme.text_ghost
                                },
                            )))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.user_input_answer.clone()),
                            )
                    }),
                )
                .child(
                    div()
                        .mt(px(8.0))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .children(back)
                        .child(div().flex_1())
                        .children(dismiss)
                        .child(continue_button),
                ),
        )
    }

    // ── Composer ───────────────────────────────────────────────────────────

    pub(super) fn render_provider_model_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let session = self.selected_session();
        let provider = session.map(|session| session.provider).unwrap_or_default();
        let selected_model = session.and_then(|session| self.catalog_model_id_for_session(session));
        let selected_model_name = self.model_display_name(provider, selected_model);
        let locked_provider = session
            .filter(|session| !session.messages.is_empty())
            .map(|session| session.provider);
        let picker_enabled = session.is_some_and(|session| session.can_choose_model(provider));

        if !picker_enabled {
            return div()
                .h(px(24.0))
                .px(px(7.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(provider_mark(
                    provider,
                    10.5,
                    provider_color(&theme, provider).opacity(0.9),
                ))
                .child(
                    div()
                        .max_w(px(210.0))
                        .truncate()
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(selected_model_name)),
                )
                .into_any_element();
        }

        let search_query = self.model_search.read(cx).content().to_owned();
        let normalized_query = search_query.trim().to_ascii_lowercase();
        let searching = !normalized_query.is_empty();
        let selected_tab = self.model_picker_tab;
        let selected_model = selected_model.map(str::to_owned);
        let probes = self.probes.clone();
        let disabled_providers = self.state.disabled_providers.clone();
        let pending_discoveries = self.provider_model_discoveries_pending.clone();
        let favorites = self.state.favorite_models.clone();
        let weak = cx.entity().downgrade();
        let search = self.model_search.clone();
        let search_focus = search.read(cx).focus_handle(cx);
        let empty_focus = self.model_picker_empty_focus.clone();
        let no_providers = self.model_picker_has_no_providers();

        let handle = {
            let reset_weak = weak.clone();
            let reset_search = search.clone();
            let picker_focus = search_focus.clone();
            let empty_picker_focus = empty_focus.clone();
            self.menu_handle_with(MODEL_PICKER_MENU_ID, cx, move |open, window, cx| {
                // The empty state draws no filter field, so the handle the
                // deferred focus below targets depends on which body opened.
                let mut empty = false;
                let _ = reset_weak.update(cx, |this, cx| {
                    if open {
                        empty = this.model_picker_has_no_providers();
                        let provider = this
                            .selected_session()
                            .map(|session| session.provider)
                            .unwrap_or_default();
                        // A draft can sit on a provider that was since switched
                        // off; open onto the first usable provider instead of a
                        // tab whose rows the filter would leave empty.
                        let locked = this
                            .selected_session()
                            .is_some_and(|session| !session.messages.is_empty());
                        let provider =
                            if !locked && this.state.disabled_providers.contains(&provider) {
                                ProviderKind::ALL
                                    .into_iter()
                                    .find(|kind| this.provider_enabled(*kind))
                                    .unwrap_or(provider)
                            } else {
                                provider
                            };
                        this.model_picker_tab = if this.state.model_picker_favorites_only {
                            ModelPickerTab::Favorites
                        } else {
                            ModelPickerTab::Provider(provider)
                        };
                        // Opening re-runs the tab's catalog discovery so models
                        // authored since launch appear without a restart; the
                        // other rails refresh when selected, not all at once.
                        this.refresh_provider_model_discovery(provider);
                        this.model_picker_highlight = None;
                        reset_search.update(cx, |search, cx| search.clear(cx));
                        this.reveal_selected_picker_model();
                    } else {
                        let focus_handle = this.composer.read(cx).focus();
                        window.focus(&focus_handle, cx);
                    }
                    cx.notify();
                });
                if open {
                    // The panel is deferred, so its input joins the dispatch
                    // tree only after the deferred draw — same two-frame wait
                    // the menus need before they can take focus. The reveal is
                    // re-issued here too: a parked scroll request resolves
                    // against the viewport bounds of the *previous* paint, so
                    // on the container's first-ever paint it reads a zeroed
                    // viewport, lands wrong, and is consumed. By this frame
                    // the panel has painted real bounds to resolve against.
                    let picker_focus = if empty {
                        empty_picker_focus.clone()
                    } else {
                        picker_focus.clone()
                    };
                    let reveal_weak = reset_weak.clone();
                    window.on_next_frame(move |window, _| {
                        window.on_next_frame(move |window, cx| {
                            window.focus(&picker_focus, cx);
                            let _ = reveal_weak.update(cx, |this, _| {
                                this.reveal_selected_picker_model();
                            });
                        });
                    });
                }
            })
        };

        // Only while the panel is open: this clones every installed provider's
        // model list, and the closed picker is on the composer's every frame.
        // Built out here rather than in the body so the key handler and the
        // rendered rows index one ordering and cannot disagree about what
        // `enter` selects.
        let available_models = Rc::new(if handle.is_open() {
            visible_picker_models(
                &probes,
                &favorites,
                &disabled_providers,
                locked_provider,
                selected_tab,
                &normalized_query,
            )
        } else {
            Vec::new()
        });
        let highlight = self
            .model_picker_highlight
            .filter(|index| *index < available_models.len());
        let scroll = self.model_picker_scroll.clone();
        let scrollbar_state = self.model_picker_scrollbar.clone();

        // With nothing to pick from, naming a model the app cannot run would
        // be a lie. The chip says so instead, and stays a trigger because the
        // panel behind it is where the fix lives. Icon plus wording carry the
        // state on their own, so the warning tint is never the only signal.
        let trigger = if no_providers {
            MenuChip::new("composer-provider-model")
                .icon("icons/alert.svg", theme.warning)
                .label(tr!("models.no_providers"))
        } else {
            MenuChip::new("composer-provider-model")
                .provider(provider, provider_color(&theme, provider).opacity(0.9))
                .label(selected_model_name)
        };

        popover(
            trigger.caret(false).selected(handle.is_open()),
            &handle,
            MenuAlign::AboveLeft,
            move |popover, _window, _cx| {
                let popover = popover.clone();
                let available_models = available_models.clone();

                if no_providers {
                    return model_picker_empty_state(&theme, &empty_focus, popover, weak.clone());
                }

                let mut sidebar = div()
                    .w(px(50.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.0))
                    .p(px(5.0))
                    .rounded_tl(px(12.0))
                    .rounded_bl(px(12.0))
                    .bg(theme.canvas)
                    .border_r_1()
                    .border_color(theme.border);

                let favorites_selected = selected_tab == ModelPickerTab::Favorites && !searching;
                let favorite_weak = weak.clone();
                sidebar = sidebar
                    .child(
                        div()
                            .id("model-tab-favorites")
                            .w(px(38.0))
                            .h(px(38.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_default()
                            .when(favorites_selected, |element| {
                                element.bg(theme.overlay_strong)
                            })
                            .hover(|element| element.bg(theme.overlay))
                            .child(icon(
                                "icons/star.svg",
                                17.0,
                                if favorites_selected {
                                    theme.text
                                } else {
                                    theme.text_tertiary
                                },
                            ))
                            .on_click(move |_, _, cx| {
                                let _ = favorite_weak.update(cx, |this, cx| {
                                    this.select_model_picker_tab_from_rail(
                                        ModelPickerTab::Favorites,
                                        cx,
                                    );
                                });
                            }),
                    )
                    .child(div().w(px(34.0)).h(px(1.0)).my(px(3.0)).bg(theme.border));

                // One predicate with the `tab` cycle, so clicking and cycling
                // agree on which tabs are usable.
                let rail_tabs = visible_picker_tabs(&probes, &disabled_providers, locked_provider);
                for kind in ProviderKind::ALL {
                    // A provider with no CLI on the machine, or one switched
                    // off in the Providers settings, leaves the rail entirely
                    // rather than sitting there dimmed: a tab that can never
                    // open only advertises a choice settings already ruled
                    // out. Being locked out by the current session is a
                    // different claim — that tab stays, dimmed, because it is
                    // true only until the next session.
                    if !picker_rail_shows_provider(
                        &probes,
                        &disabled_providers,
                        locked_provider,
                        kind,
                    ) {
                        continue;
                    }
                    let usable = rail_tabs.contains(&ModelPickerTab::Provider(kind));
                    let selected = selected_tab == ModelPickerTab::Provider(kind) && !searching;
                    let tab_weak = weak.clone();
                    sidebar = sidebar.child(
                        div()
                            .id(SharedString::from(format!("model-tab-{}", kind.id())))
                            .w(px(38.0))
                            .h(px(38.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_default()
                            .when(selected, |element| element.bg(theme.overlay_strong))
                            .when(!usable, |element| element.opacity(0.35))
                            .when(usable, |element| {
                                element.hover(|element| element.bg(theme.overlay)).on_click(
                                    move |_, _, cx| {
                                        let _ = tab_weak.update(cx, |this, cx| {
                                            this.select_model_picker_tab_from_rail(
                                                ModelPickerTab::Provider(kind),
                                                cx,
                                            );
                                        });
                                    },
                                )
                            })
                            .child(provider_mark(
                                kind,
                                18.0,
                                provider_color(&theme, kind).opacity(if selected {
                                    1.0
                                } else {
                                    0.82
                                }),
                            )),
                    );
                }

                let search_input = div()
                    .h(px(52.0))
                    .px(px(12.0))
                    .pt(px(10.0))
                    .pb(px(8.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .w_full()
                            .h(px(34.0))
                            .px(px(10.0))
                            .rounded(px(9.0))
                            // The pane behind is `surface`; a white field
                            // would vanish into it.
                            .bg(theme.raised)
                            .flex()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(search.clone())),
                    );

                let mut rows = div()
                    .id("model-picker-list")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .p(px(9.0));
                if available_models.is_empty() {
                    let label = if searching {
                        tr!("models.none_found")
                    } else if selected_tab == ModelPickerTab::Favorites {
                        tr!("models.favorite_hint")
                    } else if matches!(
                        selected_tab,
                        ModelPickerTab::Provider(provider)
                            if pending_discoveries.contains(&provider)
                    ) {
                        tr!("models.loading")
                    } else {
                        tr!("models.none_reported")
                    };
                    rows = rows.child(
                        div()
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_ghost)
                            .child(label),
                    );
                }

                for (row_index, (kind, model)) in available_models.iter().enumerate() {
                    let kind = *kind;
                    let is_selected =
                        kind == provider && selected_model.as_deref() == Some(model.id.as_str());
                    let is_highlighted = highlight == Some(row_index);
                    let is_favorite = favorites
                        .iter()
                        .any(|favorite| favorite.provider == kind && favorite.model == model.id);
                    let model_id = model.id.clone();
                    let select_weak = weak.clone();
                    let select_popover = popover.clone();
                    let favorite_model_id = model.id.clone();
                    let favorite_weak = weak.clone();
                    let subtitle = model_picker_subtitle(kind, model.sub_provider.as_deref());
                    rows = rows.child(
                        div()
                            .id(SharedString::from(format!(
                                "model-row-{}-{}",
                                kind.id(),
                                model.id
                            )))
                            .h(px(58.0))
                            .px(px(12.0))
                            .rounded(px(9.0))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .cursor_default()
                            // Reserved on every row so highlighting one cannot
                            // resize it and shift the list by a pixel.
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .when(is_selected, |element| element.bg(theme.overlay_strong))
                            // The keyboard cursor reads as a ring rather than a
                            // fill, so it stays legible on the current model's
                            // already-filled row.
                            .when(is_highlighted, |element| {
                                element.bg(theme.overlay).border_color(theme.accent)
                            })
                            .hover(|element| element.bg(theme.overlay))
                            .active(|element| element.opacity(0.85))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(sp(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child(SharedString::from(model.name.clone())),
                                    )
                                    .child(
                                        div()
                                            .mt(px(4.0))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(provider_mark(
                                                kind,
                                                10.5,
                                                provider_color(&theme, kind).opacity(0.85),
                                            ))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                                    .text_color(theme.text_tertiary)
                                                    .child(SharedString::from(subtitle)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "favorite-model-{}-{}",
                                        kind.id(),
                                        model.id
                                    )))
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|element| element.bg(theme.overlay_strong))
                                    .child(icon(
                                        if is_favorite {
                                            "icons/star-filled.svg"
                                        } else {
                                            "icons/star.svg"
                                        },
                                        14.0,
                                        if is_favorite {
                                            theme.favorite
                                        } else {
                                            theme.text_ghost
                                        },
                                    ))
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = favorite_weak.update(cx, |this, cx| {
                                            this.toggle_favorite_model(
                                                kind,
                                                favorite_model_id.clone(),
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .on_click(move |_, window, cx| {
                                let _ = select_weak.update(cx, |this, cx| {
                                    this.choose_model(kind, model_id.clone(), cx);
                                });
                                select_popover.close(window, cx);
                            }),
                    );
                }

                let next_models = available_models.clone();
                let previous_models = available_models.clone();
                let confirm_models = available_models.clone();
                let next_weak = weak.clone();
                let previous_weak = weak.clone();
                let next_tab_weak = weak.clone();
                let previous_tab_weak = weak.clone();
                let confirm_weak = weak.clone();
                let confirm_popover = popover.clone();
                div()
                    .w(px(460.0))
                    .h(px(390.0))
                    .rounded(px(13.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.raised)
                    .shadow_lg()
                    .flex()
                    // The filter field keeps focus and the selected row is only
                    // drawn, never focused — the same split Zed's picker uses.
                    // These arrive as actions bound to `RakuMenu > TextInput`,
                    // which is the only way to claim a key out from under a
                    // focused text field.
                    .on_action(move |_: &SelectNextEntry, _, cx| {
                        let _ = next_weak.update(cx, |this, cx| {
                            this.move_model_picker_highlight("down", &next_models, cx);
                        });
                    })
                    .on_action(move |_: &SelectPreviousEntry, _, cx| {
                        let _ = previous_weak.update(cx, |this, cx| {
                            this.move_model_picker_highlight("up", &previous_models, cx);
                        });
                    })
                    .on_action(move |_: &SelectNextTab, _, cx| {
                        let _ = next_tab_weak.update(cx, |this, cx| {
                            this.cycle_model_picker_tab("down", cx);
                        });
                    })
                    .on_action(move |_: &SelectPreviousTab, _, cx| {
                        let _ = previous_tab_weak.update(cx, |this, cx| {
                            this.cycle_model_picker_tab("up", cx);
                        });
                    })
                    .on_action(move |_: &ConfirmEntry, window, cx| {
                        let _ = confirm_weak.update(cx, |this, cx| {
                            this.choose_highlighted_model(&confirm_models, cx);
                        });
                        confirm_popover.close(window, cx);
                        window.refresh();
                    })
                    .child(sidebar)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .rounded_tr(px(12.0))
                            .rounded_br(px(12.0))
                            .bg(theme.surface)
                            .child(search_input)
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .relative()
                                    .child(rows)
                                    .child(scrollbar::vertical(&scroll, &scrollbar_state)),
                            ),
                    )
                    .into_any_element()
            },
        )
    }

    /// Move the picker's drawn selection. Nothing is focused: the filter field
    /// keeps focus so typing continues to narrow the list.
    fn move_model_picker_highlight(
        &mut self,
        key: &str,
        models: &[(ProviderKind, ProviderModel)],
        cx: &mut Context<Self>,
    ) {
        let current = self
            .model_picker_highlight
            .filter(|index| *index < models.len());
        let Some(next) = next_picker_highlight(current, models.len(), key) else {
            return;
        };
        self.model_picker_highlight = Some(next);
        self.model_picker_scroll.scroll_to_item(next);
        cx.notify();
    }

    /// Step the sidebar rail to the adjacent usable tab, wrapping at both
    /// ends. `tab`/`shift-tab` land here from under the focused filter field,
    /// the same route the arrows take. A live query hides which tab is
    /// selected and searches across all of them, so cycling waits until the
    /// field is cleared.
    fn cycle_model_picker_tab(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.model_search.read(cx).content().trim().is_empty() {
            return;
        }
        let locked_provider = self
            .selected_session()
            .filter(|session| !session.messages.is_empty())
            .map(|session| session.provider);
        let tabs = visible_picker_tabs(
            &self.probes,
            &self.state.disabled_providers,
            locked_provider,
        );
        let current = tabs.iter().position(|tab| *tab == self.model_picker_tab);
        let Some(next) = next_picker_highlight(current, tabs.len(), key) else {
            return;
        };
        self.select_model_picker_tab(tabs[next], cx);
    }

    /// Bring the current model's row into view whenever the picker shows the
    /// unfiltered list — on open, on a cleared query, and on tab switches.
    ///
    /// The request parks in the scroll handle until the row list next paints,
    /// so it may be issued from the open toggle before the deferred panel
    /// exists, and a tab whose models are still loading reveals the row once
    /// they arrive. Without a row to reveal it falls back to the top, so a
    /// scroll offset from an earlier open never leaks into a fresh list.
    pub(super) fn reveal_selected_picker_model(&self) {
        let session = self.selected_session();
        let provider = session.map(|session| session.provider).unwrap_or_default();
        let selected_model = session.and_then(|session| self.catalog_model_id_for_session(session));
        let locked_provider = session
            .filter(|session| !session.messages.is_empty())
            .map(|session| session.provider);
        let index = visible_picker_models(
            &self.probes,
            &self.state.favorite_models,
            &self.state.disabled_providers,
            locked_provider,
            self.model_picker_tab,
            "",
        )
        .iter()
        .position(|(kind, model)| *kind == provider && selected_model == Some(model.id.as_str()))
        .unwrap_or(0);
        self.model_picker_scroll.scroll_to_item(index);
    }

    /// Take the row the selection is on, defaulting to the first so `enter`
    /// works the moment the panel opens.
    fn choose_highlighted_model(
        &mut self,
        models: &[(ProviderKind, ProviderModel)],
        cx: &mut Context<Self>,
    ) {
        let Some((kind, model)) = models.get(self.model_picker_highlight.unwrap_or(0)) else {
            return;
        };
        let (kind, model_id) = (*kind, model.id.clone());
        self.choose_model(kind, model_id, cx);
    }

    pub(super) fn render_model_traits_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::current(cx);
        let session = self.selected_session()?;
        let model = self.model_metadata_for_session(session)?;
        if model.reasoning_efforts.is_empty()
            && model.service_tiers.is_empty()
            && model.context_windows.is_empty()
        {
            return None;
        }

        let selected_effort = session
            .reasoning_effort
            .as_deref()
            .filter(|selected| {
                model
                    .reasoning_efforts
                    .iter()
                    .any(|option| option.id == *selected)
            })
            .or(model.default_reasoning_effort.as_deref())
            .or_else(|| {
                model
                    .reasoning_efforts
                    .first()
                    .map(|option| option.id.as_str())
            })
            .map(str::to_owned);
        let effort_label = selected_effort.as_deref().and_then(|selected| {
            model
                .reasoning_efforts
                .iter()
                .find(|option| option.id == selected)
                .map(|option| option.label.clone())
        });

        let selected_tier = session
            .service_tier
            .as_deref()
            .filter(|selected| {
                *selected == "default"
                    || model
                        .service_tiers
                        .iter()
                        .any(|option| option.id == *selected)
            })
            .or(model.default_service_tier.as_deref())
            .unwrap_or("default")
            .to_owned();
        let tier_label = if selected_tier == "default" {
            tr!("models.standard")
        } else {
            model
                .service_tiers
                .iter()
                .find(|option| option.id == selected_tier)
                .map(|option| option.label.clone())
                .unwrap_or_else(|| selected_tier.clone())
        };
        let selected_window = session
            .context_window
            .as_deref()
            .filter(|selected| {
                model
                    .context_windows
                    .iter()
                    .any(|option| option.id == *selected)
            })
            .or(model.default_context_window.as_deref())
            .or_else(|| {
                model
                    .context_windows
                    .first()
                    .map(|option| option.id.as_str())
            })
            .map(str::to_owned);
        // A non-default window changes what the session costs and how much it
        // can hold, so it reads on the chip rather than only inside the menu.
        let window_label = selected_window
            .as_deref()
            .filter(|selected| model.default_context_window.as_deref() != Some(selected))
            .and_then(|selected| {
                model
                    .context_windows
                    .iter()
                    .find(|option| option.id == selected)
                    .map(|option| option.label.clone())
            });

        let fast = selected_tier == "fast" || tier_label.eq_ignore_ascii_case("fast");
        let trigger_label = match (
            effort_label.unwrap_or_else(|| tier_label.clone()),
            window_label,
        ) {
            (label, Some(window)) => format!("{label} · {window}"),
            (label, None) => label,
        };
        let reasoning_efforts = model.reasoning_efforts.clone();
        let default_effort = model.default_reasoning_effort.clone();
        let service_tiers = model.service_tiers.clone();
        let context_windows = model.context_windows.clone();
        let default_window = model.default_context_window.clone();
        let default_tier = model
            .default_service_tier
            .clone()
            .unwrap_or_else(|| "default".to_owned());
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle("model-traits", cx);
        Some(dropdown_menu(
            MenuChip::new("model-traits")
                .when(fast, |trigger| {
                    trigger.icon("icons/zap.svg", theme.text_secondary)
                })
                .label(trigger_label)
                .caret(false)
                .selected(handle.is_open()),
            "model-traits-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |_| {
                let mut items = Vec::new();
                if !reasoning_efforts.is_empty() {
                    items.push(MenuItem::Header(tr!("models.reasoning").into()));
                    for option in reasoning_efforts.clone() {
                        let weak = weak.clone();
                        let effort = option.id;
                        let is_default = default_effort.as_deref() == Some(effort.as_str());
                        let selected = selected_effort.as_deref() == Some(effort.as_str());
                        items.push(
                            traits_choice(theme, option.label, is_default, selected).on_click(
                                move |_, cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.set_reasoning_effort(effort.clone(), cx);
                                    });
                                },
                            ),
                        );
                    }
                }
                if !service_tiers.is_empty() {
                    if !reasoning_efforts.is_empty() {
                        items.push(MenuItem::Separator);
                    }
                    items.push(MenuItem::Header(tr!("models.service_tier").into()));
                    let weak_standard = weak.clone();
                    items.push(
                        traits_choice(
                            theme,
                            tr!("models.standard"),
                            default_tier == "default",
                            selected_tier == "default",
                        )
                        .on_click(move |_, cx| {
                            let _ = weak_standard.update(cx, |this, cx| {
                                this.set_service_tier("default".to_owned(), cx);
                            });
                        }),
                    );
                    for option in service_tiers.clone() {
                        let weak = weak.clone();
                        let tier = option.id;
                        let is_default = default_tier == tier;
                        let selected = selected_tier == tier;
                        items.push(
                            traits_choice(theme, option.label, is_default, selected).on_click(
                                move |_, cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.set_service_tier(tier.clone(), cx);
                                    });
                                },
                            ),
                        );
                    }
                }
                if !context_windows.is_empty() {
                    if !reasoning_efforts.is_empty() || !service_tiers.is_empty() {
                        items.push(MenuItem::Separator);
                    }
                    items.push(MenuItem::Header(tr!("models.context_window").into()));
                    for option in context_windows.clone() {
                        let weak = weak.clone();
                        let window = option.id;
                        let is_default = default_window.as_deref() == Some(window.as_str());
                        let selected = selected_window.as_deref() == Some(window.as_str());
                        items.push(
                            traits_choice(theme, option.label, is_default, selected).on_click(
                                move |_, cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.set_context_window(window.clone(), cx);
                                    });
                                },
                            ),
                        );
                    }
                }
                items
            },
        ))
    }

    pub(super) fn render_access_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let selected_mode = self
            .selected_session()
            .map(|session| session.runtime_mode)
            .unwrap_or_default();
        let access_modes = self
            .selected_session()
            .map(|session| session.provider.capabilities().access_modes)
            .unwrap_or(&RuntimeMode::ACCESS_OPTIONS);
        let label = if access_modes.contains(&selected_mode) {
            selected_mode.label()
        } else {
            tr!("mode.unavailable", mode = selected_mode.label())
        };
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle("runtime-mode", cx);
        dropdown_menu(
            MenuChip::new("runtime-mode")
                .icon(selected_mode.icon(), theme.text_tertiary)
                .label(label)
                .caret(false)
                .selected(handle.is_open()),
            "runtime-mode-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |_| {
                access_modes
                    .iter()
                    .copied()
                    .map(|option| {
                        let weak = weak.clone();
                        let selected = option == selected_mode;
                        MenuItem::custom(move |_, _| {
                            access_option_row(
                                &theme,
                                option.icon(),
                                option.label(),
                                option.description(),
                                selected,
                            )
                        })
                        .on_click(move |_, cx| {
                            let _ = weak.update(cx, |this, cx| this.set_runtime_mode(option, cx));
                        })
                    })
                    .collect()
            },
        )
    }

    /// The active plan-mode chip. `/plan` enables it from the commands list;
    /// the chip also lets the user leave plan mode.
    pub(super) fn render_plan_mode_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.selected_session()?;
        if !session.provider.capabilities().plan_mode || !session.plan_mode {
            return None;
        }
        let theme = Theme::current(cx);
        let focus = self.transcript_control_focus("composer-plan-mode", cx);
        let weak = cx.entity().downgrade();
        let key_weak = weak.clone();
        Some(
            div()
                .id("composer-plan-mode")
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                .h(px(24.0))
                .px(px(7.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border.opacity(0.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(sp(14.0))
                .bg(theme.accent.opacity(0.1))
                .text_color(theme.accent)
                .child(icon("icons/list.svg", 10.5, theme.accent))
                .child(tr!("mode.plan"))
                .hover(|chip| chip.bg(theme.overlay))
                .focus_visible(|chip| chip.border_color(theme.accent))
                .tooltip(Tooltip::text(tr!("mode.plan_on_tooltip")))
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.set_plan_mode(false, cx));
                })
                .on_key_down(move |event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        let _ = key_weak.update(cx, |this, cx| this.set_plan_mode(false, cx));
                        cx.stop_propagation();
                    }
                })
                .into_any_element(),
        )
    }

    /// The thread-goal chip: present only while the provider reports a goal,
    /// it pairs a target icon with the status phrase (and budget consumption)
    /// and opens the goal dialog. `/goal` is the keyboard route to the same
    /// surface.
    pub(super) fn render_goal_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.selected_session()?;
        let goal = session.thread_goal.as_ref()?;
        let session_id = session.id;
        let theme = Theme::current(cx);
        let color = super::goal_dialog::goal_status_color(goal.status, &theme);
        // Elapsed pursuit time accrues only while a turn actually runs,
        // matching how the provider accounts it.
        let live_elapsed_seconds = (goal.status == crate::model::ThreadGoalStatus::Active
            && session.is_busy())
        .then(|| self.goal_observed_at.get(&session_id))
        .flatten()
        .map_or(0, |observed| observed.elapsed().as_secs() as i64);
        let label = super::goal_dialog::goal_chip_label(goal, live_elapsed_seconds);
        let objective = goal.objective.clone();
        let weak = cx.entity().downgrade();
        Some(
            div()
                .id("composer-goal")
                .h(px(24.0))
                .px(px(7.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(sp(14.0))
                .text_color(color)
                .child(icon("icons/target.svg", 10.5, color))
                .child(div().max_w(px(220.0)).truncate().child(label))
                .hover(|element| element.bg(theme.overlay))
                .tooltip(Tooltip::text(objective))
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.request_goal_dialog(session_id, None, false, cx);
                    });
                })
                .into_any_element(),
        )
    }

    /// Stage files dropped onto the composer as attachment chips. The mention
    /// each chip will submit takes the autocomplete's form: relative to the
    /// project root when the file is inside it, absolute otherwise,
    /// directories with a trailing slash.
    pub(super) fn stage_dropped_files(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.stage_attachment_paths(paths.paths(), cx) {
            return;
        }
        let focus = self.composer.read(cx).focus();
        window.focus(&focus, cx);
    }

    /// Add a workspace file using the same relative `@` reference as autocomplete.
    pub(super) fn attach_file_as_context(
        &mut self,
        relative_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = self.composer.read(cx).content(cx);
        let end = content.len();
        let separator = if content.is_empty() || content.ends_with(char::is_whitespace) {
            ""
        } else {
            " "
        };
        let mention = format!("{separator}@{relative_path} ");
        self.composer.update(cx, |input, cx| {
            input.replace_range(end..end, &mention, cx);
        });
        let focus = self.composer.read(cx).focus();
        window.focus(&focus, cx);
        cx.notify();
    }

    fn stage_attachment_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) -> bool {
        if paths.is_empty() {
            return false;
        }
        let paths = paths.to_vec();
        let daemon = self.daemon.clone();
        let draft_owner = self.selected_composer_draft_key();
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut stored = Vec::with_capacity(paths.len());
                    for source_path in paths {
                        let (name, upload, image_bytes) =
                            attachment_upload_from_path(&source_path)?;
                        let is_image = image_bytes.is_some();
                        let preview_image = image_bytes.and_then(|bytes| {
                            image_preview::image_format_for_name(&name)
                                .map(|format| Arc::new(gpui::Image::from_bytes(format, bytes)))
                        });
                        let response = daemon.client().request(
                            Uuid::nil(),
                            Uuid::nil(),
                            raku_client::Command::ImportAttachment { name, upload },
                        )?;
                        let raku_client::ResponsePayload::AttachmentStored { attachment } =
                            response
                        else {
                            anyhow::bail!("the daemon returned an invalid attachment response");
                        };
                        stored.push((attachment, preview_image, is_image));
                    }
                    Ok::<_, anyhow::Error>(stored)
                })
                .await;
            let _ = raku.update(cx, |raku, cx| match result {
                Ok(stored) => {
                    if raku.selected_composer_draft_key() != draft_owner {
                        return;
                    }
                    let mut changed = false;
                    for (attachment, preview_image, is_image) in stored {
                        changed |= raku.stage_daemon_attachment(
                            attachment.path,
                            attachment.name,
                            attachment.is_dir,
                            is_image,
                            attachment.reference,
                            preview_image,
                        );
                    }
                    if changed {
                        raku.schedule_composer_draft_save(cx);
                        cx.notify();
                    }
                }
                Err(error) => {
                    raku.show_toast(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
        true
    }

    fn stage_daemon_attachment(
        &mut self,
        path: PathBuf,
        name: String,
        is_dir: bool,
        is_image: bool,
        reference: String,
        client_preview_image: Option<Arc<gpui::Image>>,
    ) -> bool {
        if self.composer_attachments.iter().any(|attachment| {
            attachment.path == path
                || attachment.blob_reference.as_deref() == Some(reference.as_str())
        }) {
            return false;
        }
        let mut mention = path.display().to_string();
        if is_dir && !mention.ends_with('/') {
            mention.push('/');
        }
        self.composer_attachments.push(ComposerAttachment {
            path,
            client_preview_image,
            mention,
            name: SharedString::from(name),
            is_dir,
            is_image,
            blob_reference: Some(reference),
            pasted_text: None,
            session_id: None,
            surface_source: None,
        });
        true
    }

    /// Stage the clipboard's primary image/file representation. On-disk paths
    /// reuse drop handling immediately; raw image bytes are copied into Raku's
    /// durable blob store on the background executor before their chip appears.
    pub(super) fn stage_pasted_attachments(
        &mut self,
        entries: Vec<ClipboardEntry>,
        cx: &mut Context<Self>,
    ) {
        let mut paths = Vec::new();
        let mut images = Vec::new();
        for entry in entries {
            match entry {
                ClipboardEntry::Image(image) if !image.bytes.is_empty() => images.push(image),
                ClipboardEntry::ExternalPaths(external) => {
                    paths.extend(external.paths().iter().cloned())
                }
                ClipboardEntry::String(_) | ClipboardEntry::Image(_) => {}
            }
        }
        self.stage_attachment_paths(&paths, cx);
        if images.is_empty() {
            return;
        }

        let daemon = self.daemon.clone();
        let draft_owner = self.selected_composer_draft_key();
        cx.spawn(async move |raku, cx| {
            let stored = cx
                .background_executor()
                .spawn(async move {
                    let image_count = images.len();
                    images
                        .into_iter()
                        .enumerate()
                        .map(|(index, image)| {
                            let preview_image = Arc::new(image);
                            let bytes = preview_image.bytes.clone();
                            let response = daemon
                                .client()
                                .request(
                                    Uuid::nil(),
                                    Uuid::nil(),
                                    raku_client::Command::StoreBlob {
                                        mime_type: preview_image.format.mime_type().to_owned(),
                                        bytes,
                                    },
                                )
                                .map_err(|error| error.to_string())?;
                            let raku_client::ResponsePayload::BlobStored { reference, path } =
                                response
                            else {
                                return Err("the daemon returned an invalid blob response".into());
                            };
                            let extension = path
                                .extension()
                                .and_then(|extension| extension.to_str())
                                .unwrap_or("png");
                            let name = if image_count == 1 {
                                format!("image.{extension}")
                            } else {
                                format!("image-{}.{extension}", index + 1)
                            };
                            Ok::<_, String>((path, name, reference, preview_image))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .await;
            let _ = raku.update(cx, |raku, cx| match stored {
                Ok(stored) => {
                    if raku.selected_composer_draft_key() != draft_owner {
                        return;
                    }
                    let mut staged = false;
                    for (path, name, reference, preview_image) in stored {
                        staged |= raku.stage_daemon_attachment(
                            path,
                            name,
                            false,
                            true,
                            reference,
                            Some(preview_image),
                        );
                    }
                    if staged {
                        raku.schedule_composer_draft_save(cx);
                        cx.notify();
                    }
                }
                Err(error) => {
                    raku.show_toast(tr!("errors.store_pasted_image", error = error));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Stage a long text paste as a collapsible text snippet attachment.
    /// File bytes are materialized via the daemon in the background, while the
    /// in-memory text snippet is preserved so clicking "Show in text field" can
    /// immediately unpack it back into the composer.
    pub(super) fn stage_pasted_text_snippet(&mut self, text: String, cx: &mut Context<Self>) {
        let title = crate::input::pasted_text_title(&text);
        self.stage_named_text_snippet(title, text, cx);
    }

    /// Stage an excerpt from a right-panel artifact/file preview as a
    /// collapsible snippet carrying its `Source: <path>` header.
    pub(super) fn stage_file_excerpt_snippet(
        &mut self,
        display_path: &str,
        excerpt: String,
        cx: &mut Context<Self>,
    ) {
        let (title, content) =
            super::artifacts::format_file_excerpt_snippet(display_path, &excerpt);
        self.stage_named_text_snippet(title, content, cx);
    }

    fn stage_named_text_snippet(&mut self, title: String, text: String, cx: &mut Context<Self>) {
        self.stage_named_text_snippet_with_surface(title, text, None, cx);
    }

    pub(super) fn stage_named_text_snippet_with_surface(
        &mut self,
        title: String,
        text: String,
        surface_source: Option<ComposerSurfaceSource>,
        cx: &mut Context<Self>,
    ) {
        let draft_owner = self.selected_composer_draft_key();
        self.stage_named_text_snippet_for_draft(draft_owner, title, text, surface_source, cx);
    }

    pub(super) fn stage_named_text_snippet_for_draft(
        &mut self,
        draft_owner: Option<crate::persistence::ComposerDraftKey>,
        title: String,
        text: String,
        surface_source: Option<ComposerSurfaceSource>,
        cx: &mut Context<Self>,
    ) {
        let daemon = self.daemon.clone();
        let text_bytes = text.as_bytes().to_vec();
        cx.spawn(async move |raku, cx| {
            let stored = cx
                .background_executor()
                .spawn(async move {
                    let file_name = format!("pasted-text-{}.txt", &Uuid::new_v4().to_string()[..8]);
                    let response = daemon.client().request(
                        Uuid::nil(),
                        Uuid::nil(),
                        raku_client::Command::ImportAttachment {
                            name: file_name,
                            upload: raku_client::attachments::AttachmentUpload::File {
                                data_base64: base64::engine::general_purpose::STANDARD
                                    .encode(&text_bytes),
                            },
                        },
                    )?;
                    let raku_client::ResponsePayload::AttachmentStored { attachment } = response
                    else {
                        anyhow::bail!("the daemon returned an invalid attachment response");
                    };
                    Ok::<_, anyhow::Error>((attachment, title, text))
                })
                .await;
            let _ = raku.update(cx, |raku, cx| match stored {
                Ok((attachment, title, text)) => {
                    let mention = attachment.path.display().to_string();
                    let staged = ComposerAttachment {
                        path: attachment.path,
                        client_preview_image: None,
                        mention,
                        name: SharedString::from(title),
                        is_dir: false,
                        is_image: false,
                        blob_reference: Some(attachment.reference),
                        pasted_text: Some(text),
                        session_id: None,
                        surface_source,
                    };
                    if raku.selected_composer_draft_key() == draft_owner {
                        raku.composer_attachments.push(staged);
                        raku.schedule_composer_draft_save(cx);
                    } else {
                        // The paste left the field the moment it was made, so a
                        // navigation during the import must keep the snippet
                        // with the draft it came from instead of dropping it.
                        raku.store_draft_attachment(draft_owner, staged, cx);
                    }
                    cx.notify();
                }
                Err(error) => {
                    raku.show_toast(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn stage_png_image_attachment_for_draft(
        &mut self,
        draft_owner: Option<crate::persistence::ComposerDraftKey>,
        name: String,
        png_bytes: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        if png_bytes.is_empty() {
            return;
        }
        let daemon = self.daemon.clone();
        let preview_image = Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, png_bytes.clone()));
        cx.spawn(async move |raku, cx| {
            let stored = cx
                .background_executor()
                .spawn(async move {
                    let response = daemon
                        .client()
                        .request(
                            Uuid::nil(),
                            Uuid::nil(),
                            raku_client::Command::StoreBlob {
                                mime_type: "image/png".to_owned(),
                                bytes: png_bytes,
                            },
                        )
                        .map_err(|error| error.to_string())?;
                    let raku_client::ResponsePayload::BlobStored { reference, path } = response
                    else {
                        return Err("the daemon returned an invalid blob response".to_owned());
                    };
                    Ok::<_, String>((path, name, reference, preview_image))
                })
                .await;
            let _ = raku.update(cx, |raku, cx| match stored {
                Ok((path, name, reference, preview_image)) => {
                    if raku.selected_composer_draft_key() == draft_owner {
                        if raku.stage_daemon_attachment(
                            path,
                            name,
                            false,
                            true,
                            reference,
                            Some(preview_image),
                        ) {
                            raku.schedule_composer_draft_save(cx);
                            cx.notify();
                        }
                    } else {
                        let mention = path.display().to_string();
                        let staged = ComposerAttachment {
                            path,
                            client_preview_image: Some(preview_image),
                            mention,
                            name: SharedString::from(name),
                            is_dir: false,
                            is_image: true,
                            blob_reference: Some(reference),
                            pasted_text: None,
                            session_id: None,
                            surface_source: None,
                        };
                        raku.store_draft_attachment(draft_owner, staged, cx);
                        cx.notify();
                    }
                }
                Err(error) => {
                    raku.show_toast(tr!("errors.store_pasted_image", error = error));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn stage_picked_browser_element(
        &mut self,
        browser_id: Uuid,
        element: &crate::browser::PickedBrowserElement,
        cx: &mut Context<Self>,
    ) {
        let Some(owner_session) = self
            .right_panel
            .read(cx)
            .session_owning_browser(browser_id, self.state.selected_session)
        else {
            return;
        };
        let draft_owner = self.composer_draft_key_for_session(owner_session);
        let payload = serde_json::json!({
            "tab_id": browser_id,
            "url": element.url,
            "title": element.title,
            "selector": element.selector,
            "tag": element.tag,
            "text": element.text,
            "bounding_box": element.bounding_box,
            "computed_styles": element.computed_styles,
        });
        let body = serde_json::to_string_pretty(&payload).unwrap_or_default();
        let formatted = crate::model::format_untrusted_surface_block(
            &format!("Browser element ({})", element.url),
            &body,
        );
        let chip_title = format!("element: {}", element.tag);
        let origin = surface_origin_from_url(&element.url);
        self.stage_named_text_snippet_for_draft(
            draft_owner,
            chip_title,
            formatted,
            Some(ComposerSurfaceSource::Browser {
                tab_id: browser_id,
                origin,
            }),
            cx,
        );
        if let Some(png) = element.screenshot_png.clone() {
            self.stage_png_image_attachment_for_draft(
                draft_owner,
                "element.png".to_owned(),
                png,
                cx,
            );
        }
    }

    pub(super) fn stage_browser_console_errors(
        &mut self,
        browser_id: Uuid,
        url: &str,
        title: &str,
        entries: &[crate::browser::BrowserConsoleEntry],
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        let Some(owner_session) = self
            .right_panel
            .read(cx)
            .session_owning_browser(browser_id, self.state.selected_session)
        else {
            return;
        };
        let draft_owner = self.composer_draft_key_for_session(owner_session);
        let body = entries
            .iter()
            .map(|entry| format!("[{}] {} ({})", entry.level, entry.text, entry.source))
            .collect::<Vec<_>>()
            .join("\n");
        let header = if title.is_empty() {
            format!("Browser console errors ({url})")
        } else {
            format!("Browser console errors — {title} ({url})")
        };
        let formatted = crate::model::format_untrusted_surface_block(&header, &body);
        let chip_title = format!("console errors ({})", entries.len());
        let origin = surface_origin_from_url(url);
        self.stage_named_text_snippet_for_draft(
            draft_owner,
            chip_title,
            formatted,
            Some(ComposerSurfaceSource::Browser {
                tab_id: browser_id,
                origin,
            }),
            cx,
        );
    }

    pub(super) fn stage_terminal_selection(
        &mut self,
        terminal_id: Uuid,
        cwd: &Path,
        selected_text: &str,
        cx: &mut Context<Self>,
    ) {
        let header = format!(
            "Terminal selection (terminal_id={}, cwd={})",
            terminal_id,
            cwd.display()
        );
        let formatted = crate::model::format_untrusted_surface_block(&header, selected_text);
        self.stage_named_text_snippet_with_surface(
            "terminal selection".to_owned(),
            formatted,
            Some(ComposerSurfaceSource::Terminal { terminal_id }),
            cx,
        );
    }

    pub(super) fn stage_terminal_failed_command(
        &mut self,
        terminal_id: Uuid,
        cwd: &Path,
        exit_code: i32,
        output: &str,
        cx: &mut Context<Self>,
    ) {
        let header = format!(
            "Terminal command failed (terminal_id={}, cwd={}, exit_code={})",
            terminal_id,
            cwd.display(),
            exit_code
        );
        let formatted = crate::model::format_untrusted_surface_block(&header, output);
        self.stage_named_text_snippet_with_surface(
            format!("terminal exit {exit_code}"),
            formatted,
            Some(ComposerSurfaceSource::Terminal { terminal_id }),
            cx,
        );
    }
}

pub(super) fn surface_origin_from_url(raw: &str) -> Option<String> {
    crate::browser::url_origin_key(raw)
}

impl Raku {

    /// Restore a collapsed text snippet attachment into the prompt text field.
    pub(super) fn expand_pasted_text_snippet(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.composer_attachments.len() {
            return;
        }
        let attachment = self.composer_attachments.remove(index);
        if let Some(text) = attachment.pasted_text {
            self.composer.update(cx, |composer, cx| {
                composer.insert_pasted_text_snippet(&text, window, cx);
            });
            let focus = self.composer.read(cx).focus();
            window.focus(&focus, cx);
        }
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }

    /// The text and attachment presentation accepted from the composer. The
    /// stored prompt keeps its `@` mentions and visible command syntax, while
    /// sent-message UI uses `display_content` and retained attachment metadata.
    pub(super) fn submission_with_attachments(
        &mut self,
        prompt: &str,
        tokens: &[crate::composer_complete::PromptToken],
        cx: &mut Context<Self>,
    ) -> Option<ComposerSubmission> {
        if self.session_link_import_pending() {
            // Enter consumes the field before emitting Submit. Keep the draft
            // intact while its conversation snapshot is being materialized.
            self.restore_unsent_composer_prompt(prompt, tokens, cx);
            self.show_toast(tr!("session.attaching"));
            cx.notify();
            return None;
        }
        if !tokens.iter().any(|token| {
            token.start == 0 && token.kind == crate::composer_complete::PromptTokenKind::Skill
        }) && self.execute_local_composer_command(prompt, cx)
        {
            return None;
        }
        // Nothing installed or switched on can run this. Refuse before the
        // draft is consumed, so the text and its attachments survive until a
        // provider is available — every send route lands here, so `enter`,
        // the button, and steering are all covered by this one check.
        if self.model_picker_has_no_providers() {
            self.restore_unsent_composer_prompt(prompt, tokens, cx);
            return None;
        }
        // A group runs no provider of its own. Its access applies to members
        // on several providers, each checked when it starts.
        if let Some(error) = self
            .selected_session()
            .filter(|session| !session.is_group())
            .and_then(|session| {
                session
                    .provider
                    .validate_access_mode(session.runtime_mode)
                    .err()
            })
        {
            self.restore_unsent_composer_prompt(prompt, tokens, cx);
            self.show_toast(error.to_string());
            return None;
        }
        // `/plan <prompt>` is Raku's plan-mode switch followed by an ordinary
        // prompt; only the prompt reaches the provider, whose CLI does not
        // implement `/plan` itself. A skill named `plan` keeps precedence.
        let plan_prompt_start = self
            .selected_session()
            .is_some_and(|session| session.provider.capabilities().plan_mode)
            .then(|| crate::composer_complete::plan_mode_prompt_start(prompt))
            .flatten()
            .filter(|_| {
                !tokens.iter().any(|token| {
                    token.start == 0
                        && token.kind == crate::composer_complete::PromptTokenKind::Skill
                })
            });
        let plan_tokens;
        let (prompt, tokens) = match plan_prompt_start {
            Some(start) => {
                plan_tokens = crate::composer_complete::PromptToken::rebased(
                    tokens,
                    &prompt[start..],
                    -(start as isize),
                );
                (&prompt[start..], plan_tokens.as_slice())
            }
            None => (prompt, tokens),
        };
        for attachment in &self.composer_attachments {
            if let (Some(reference), Some(image)) = (
                attachment.blob_reference.as_ref(),
                attachment.client_preview_image.as_ref(),
            ) {
                self.remote_images.borrow_mut().insert_ready(
                    image_preview::ImageCacheSurface::Transcript,
                    reference.clone(),
                    image.clone(),
                );
            }
        }
        let attachments = self
            .composer_attachments
            .iter()
            .cloned()
            .map(MessageAttachment::from)
            .collect::<Vec<_>>();
        let mentions = attachments
            .iter()
            .map(|attachment| attachment.mention.clone())
            .collect::<Vec<_>>();
        let submission = merged_submission(prompt, &mentions)?;
        if plan_prompt_start.is_some() {
            self.enter_plan_mode_for_submission(cx);
        }
        let leading = prompt.len() - prompt.trim_start().len();
        let tokens = crate::composer_complete::PromptToken::rebased(
            tokens,
            prompt.trim(),
            -(leading as isize),
        );
        let tokens = self.composer_prompt_tokens(prompt.trim(), &tokens);
        let display_content = (!attachments.is_empty()).then(|| prompt.trim().to_owned());
        self.composer_attachments.clear();
        self.discard_current_composer_draft(cx);
        let reply_to = self.take_group_reply_target();
        Some(ComposerSubmission {
            prompt: submission,
            display_content,
            attachments,
            tokens,
            reply_to,
        })
    }

    fn restore_unsent_composer_prompt(
        &mut self,
        prompt: &str,
        tokens: &[crate::composer_complete::PromptToken],
        cx: &mut Context<Self>,
    ) {
        if self.composer.read(cx).content(cx).is_empty() {
            self.composer.update(cx, |composer, cx| {
                composer.set_content_with_atoms(prompt.to_owned(), tokens.to_vec(), cx)
            });
        }
    }

    pub(super) fn execute_local_composer_command(
        &mut self,
        prompt: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        // A group has no provider of its own: `/resume`, `/agent`, `/plan`,
        // `/fast` and `/goal` would act on a runtime it never starts, so the
        // text goes to its members as written.
        if self.selected_session().is_some_and(AgentSession::is_group) {
            return false;
        }
        self.execute_resume_composer_command(prompt, cx)
            || self.execute_agent_command(prompt, cx)
            || self.execute_plan_mode_toggle(prompt, cx)
            || self.execute_fast_mode_toggle(prompt, cx)
            || self.execute_goal_composer_command(prompt, cx)
    }

    fn execute_plan_mode_toggle(&mut self, prompt: &str, cx: &mut Context<Self>) -> bool {
        if prompt.trim() != "/plan" {
            return false;
        }
        let Some(enabled) = self.selected_session().and_then(|session| {
            session
                .provider
                .capabilities()
                .plan_mode
                .then_some(!session.plan_mode)
        }) else {
            return false;
        };
        self.composer.update(cx, |input, cx| input.clear(cx));
        self.set_plan_mode(enabled, cx);
        true
    }

    fn execute_resume_composer_command(&mut self, prompt: &str, cx: &mut Context<Self>) -> bool {
        if !crate::composer_complete::is_resume_submission(prompt) {
            return false;
        }
        self.composer.update(cx, |input, cx| input.clear(cx));
        // Submission notifications already hold this entity mutably. Dispatch
        // after that effect returns so the window action can safely re-enter
        // Raku and move focus into the Resume picker.
        cx.defer(|cx| cx.dispatch_action(&OpenResumePicker));
        true
    }

    /// Bridge Codex's native `/goal` command without starting a turn. Reads run
    /// against the session's cached goal; mutations go to the app-server and
    /// echo back as `GoalUpdated` events.
    fn execute_goal_composer_command(&mut self, prompt: &str, cx: &mut Context<Self>) -> bool {
        use crate::composer_complete::GoalCommand;
        use crate::model::{GoalOperation, ThreadGoalStatus};
        let Some((session_id, command, current_goal)) =
            self.selected_session().and_then(|session| {
                let command = crate::composer_complete::parse_goal_submission(
                    session.provider,
                    prompt,
                    &self.slash_command_index,
                )?;
                Some((session.id, command, session.thread_goal.clone()))
            })
        else {
            return false;
        };
        match command {
            GoalCommand::Show | GoalCommand::Edit => {
                self.request_goal_dialog(session_id, None, false, cx);
            }
            GoalCommand::Pause => {
                self.dispatch_goal_operation(
                    session_id,
                    GoalOperation::Set {
                        objective: None,
                        status: Some(ThreadGoalStatus::Paused),
                        replace: false,
                    },
                    cx,
                );
            }
            GoalCommand::Resume => {
                self.dispatch_goal_operation(
                    session_id,
                    GoalOperation::Set {
                        objective: None,
                        status: Some(ThreadGoalStatus::Active),
                        replace: false,
                    },
                    cx,
                );
            }
            GoalCommand::Clear => {
                self.dispatch_goal_operation(session_id, GoalOperation::Clear, cx);
            }
            GoalCommand::Set(objective) => match &current_goal {
                // Replacing unfinished work needs a look at what it replaces;
                // the dialog carries the confirmation.
                Some(goal) if !goal.status.is_terminal() => {
                    self.request_goal_dialog(session_id, Some(objective), true, cx);
                }
                Some(_) | None => {
                    self.dispatch_goal_operation(
                        session_id,
                        GoalOperation::Set {
                            objective: Some(objective),
                            status: Some(ThreadGoalStatus::Active),
                            replace: current_goal.is_some(),
                        },
                        cx,
                    );
                }
            },
        }
        self.composer.update(cx, |input, cx| input.clear(cx));
        cx.notify();
        true
    }

    fn execute_fast_mode_toggle(&mut self, prompt: &str, cx: &mut Context<Self>) -> bool {
        let Some(next_tier) = self.selected_session().and_then(|session| {
            if !crate::composer_complete::is_fast_mode_toggle_submission(
                session.provider,
                prompt,
                &self.slash_command_index,
            ) {
                return None;
            }
            let model = self.model_metadata_for_session(session)?;
            crate::composer_complete::toggled_fast_service_tier(
                session.service_tier.as_deref(),
                &model.service_tiers,
            )
        }) else {
            return false;
        };
        let enabled = next_tier != "default";
        // Clearing emits an Edited event. Apply the tier afterward so any
        // draft refresh caused by that event cannot repaint the old choice.
        self.composer.update(cx, |input, cx| input.clear(cx));
        self.set_service_tier(next_tier, cx);
        self.show_success_toast(tr!(if enabled {
            "commands.fast_enabled"
        } else {
            "commands.fast_disabled"
        }));
        true
    }

    pub(super) fn restore_composer_submission(
        &mut self,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        self.composer_attachments = submission
            .attachments
            .into_iter()
            .map(ComposerAttachment::from)
            .collect();
        self.restore_group_reply_target(submission.reply_to);
        let content = submission.display_content.unwrap_or(submission.prompt);
        self.composer.update(cx, |input, cx| {
            input.set_content_with_atoms(content, submission.tokens, cx)
        });
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }

    /// The staged-attachment chips above the input: a thumbnail tile per
    /// image, a file-type icon and basename for everything else, each with a
    /// floating remove button — T3 Code's attachment row in graphite.
    fn render_composer_attachments(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let mut row = div()
            .px(px(14.0))
            .pt(px(2.0))
            .pb(px(8.0))
            .flex()
            .flex_wrap()
            .gap(px(8.0));
        for (index, attachment) in self.composer_attachments.iter().enumerate() {
            let menu = self.menu_handle(format!("composer-attachment-{index}-menu"), cx);
            let can_reveal = true;
            let surface_source = attachment.surface_source.clone();
            let preview_name = attachment
                .session_id
                .map(|_| format!("{}.md", attachment.name));
            let preview_file = right_panel::AttachmentFile::for_preview(
                &attachment.path,
                attachment.blob_reference.as_deref(),
                preview_name.as_deref().unwrap_or(&attachment.name),
                attachment.is_dir,
                attachment.is_image,
            );
            let reveal_path = attachment.path.clone();

            if attachment.pasted_text.is_some() || attachment.session_id.is_some() {
                let text = attachment.pasted_text.as_deref().unwrap_or_default();
                let session_id = attachment.session_id;
                let title = attachment.name.clone();
                let detail_id = session_id.unwrap_or_else(|| {
                    super::components::pasted_text_view_id(
                        attachment.blob_reference.as_deref(),
                        text,
                    )
                });
                let detail_name = title.clone();
                let detail_text = SharedString::from(text);
                let key_name = title.clone();
                let key_text = SharedString::from(text);
                let key_menu = menu.clone();
                let remove = div()
                    .id(SharedString::from(format!(
                        "composer-attachment-remove-{index}"
                    )))
                    .w(px(16.0))
                    .h(px(16.0))
                    .flex_none()
                    .tab_index(0)
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_default()
                    .hover(|element| element.bg(theme.overlay_strong))
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .child(icon("icons/x.svg", 9.0, theme.text_tertiary))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if index < this.composer_attachments.len() {
                            this.composer_attachments.remove(index);
                            this.schedule_composer_draft_save(cx);
                            cx.notify();
                        }
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            if index < this.composer_attachments.len() {
                                this.composer_attachments.remove(index);
                                this.schedule_composer_draft_save(cx);
                                cx.notify();
                            }
                            cx.stop_propagation();
                        }
                    }));
                let tile = if session_id.is_some() {
                    super::components::session_link_chip(&theme, &title)
                } else {
                    super::components::pasted_text_chip(&theme, &title)
                }
                .id(SharedString::from(format!("composer-attachment-{index}")))
                .pr(px(4.0))
                .track_focus(menu.trigger_focus_handle())
                .tab_index(0)
                .focus_visible(|style| style.border_color(theme.accent))
                .tooltip(Tooltip::text(if session_id.is_some() {
                    tr!("session.open", name = title)
                } else {
                    title.to_string()
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_text_attachment(
                        session_id,
                        detail_id,
                        detail_name.clone(),
                        detail_text.clone(),
                        cx,
                    );
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    if matches!(key, "enter" | "space") {
                        this.open_text_attachment(
                            session_id,
                            detail_id,
                            key_name.clone(),
                            key_text.clone(),
                            cx,
                        );
                        cx.stop_propagation();
                    } else if key == "f10" && event.keystroke.modifiers.shift {
                        key_menu.open_context_menu(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(remove);

                // Expanding back into the field is no longer the primary
                // action, but it is the only way to edit the pasted text, so
                // the menu keeps it within reach of both pointer and keyboard.
                let expand_weak = cx.entity().downgrade();
                let share_surface_source = surface_source.clone();
                row = row.child(context_menu(
                    tile,
                    SharedString::from(format!("composer-attachment-{index}-context-menu")),
                    &menu,
                    move |cx| {
                        let expand_weak = expand_weak.clone();
                        let share_weak = expand_weak.clone();
                        let mut items = if let Some(session_id) = session_id {
                            super::session_links::session_link_menu_items(
                                session_id,
                                preview_file.clone(),
                                expand_weak.clone(),
                            )
                        } else {
                            vec![MenuItem::new(
                                tr!("composer.show_in_text_field"),
                                move |window, cx| {
                                    let _ = expand_weak.update(cx, |this, cx| {
                                        this.expand_pasted_text_snippet(index, window, cx);
                                    });
                                },
                            )]
                        };
                        items.extend(image_preview::attachment_menu_items(
                            reveal_path.clone(),
                            can_reveal,
                        ));
                        items.extend(
                            share_weak
                                .read_with(cx, |this, cx| {
                                    this.share_live_menu_items(
                                        share_surface_source.clone(),
                                        share_weak.clone(),
                                        cx,
                                    )
                                })
                                .unwrap_or_default(),
                        );
                        items
                    },
                ));
                continue;
            }

            let icon_path = if attachment.is_dir {
                "icons/folder.svg"
            } else {
                super::right_panel::file_icon_for_path(&attachment.mention)
            };
            let mut tile = div()
                .id(SharedString::from(format!("composer-attachment-{index}")))
                .relative()
                .flex_none()
                .h(px(COMPOSER_ATTACHMENT_SIZE))
                .rounded(px(8.0))
                .overflow_hidden()
                .border_1()
                .border_color(theme.border)
                .bg(theme.inset)
                .track_focus(menu.trigger_focus_handle())
                .tab_index(0)
                .focus_visible(|style| style.border_color(theme.accent));
            let attachment_image = attachment.client_preview_image.clone().or_else(|| {
                attachment
                    .is_image
                    .then(|| {
                        attachment.blob_reference.as_deref().and_then(|reference| {
                            self.image_for_reference(
                                image_preview::ImageCacheSurface::Root,
                                reference,
                                Some(&attachment.path),
                                Some(attachment.name.as_ref()),
                                cx,
                            )
                        })
                    })
                    .flatten()
            });
            let can_reveal = true;
            // A loaded image shows whole at the row's shared height, and is
            // its own affordance; everything else is a square labeled chip.
            let shows_image = attachment.is_image && attachment_image.is_some();
            if !shows_image {
                tile = tile
                    .w(px(COMPOSER_ATTACHMENT_SIZE))
                    .tooltip(Tooltip::text(if preview_file.is_some() {
                        tr!("attachments.open_preview", name = attachment.name)
                    } else {
                        format!("@{}", attachment.mention)
                    }));
            }
            if attachment.is_image {
                if let Some(attachment_image) = attachment_image.as_ref() {
                    let preview_image = attachment_image.clone();
                    let preview_name = attachment.name.clone();
                    let preview_path = attachment.path.clone();
                    tile = tile.child(
                        div()
                            .id(SharedString::from(format!(
                                "composer-attachment-{index}-preview"
                            )))
                            .cursor_zoom_in()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_image_preview(
                                    preview_image.clone(),
                                    preview_name.clone(),
                                    Some(preview_path.clone()),
                                    window,
                                    cx,
                                );
                                cx.stop_propagation();
                            }))
                            .child(fixed_height_image(
                                attachment_image.clone(),
                                // Inside the tile's 1px border.
                                px(COMPOSER_ATTACHMENT_SIZE - 2.0),
                                px(COMPOSER_IMAGE_ATTACHMENT_MAX_WIDTH),
                                px(7.0),
                            )),
                    );
                } else {
                    tile = tile.child(
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon("icons/file-types/image.svg", 16.0, theme.text_ghost)),
                    );
                }
            } else {
                tile = tile.child(
                    div()
                        .size_full()
                        .px(px(5.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(5.0))
                        .child(icon(icon_path, 16.0, theme.text_tertiary))
                        .child(
                            div().w_full().flex().justify_center().child(
                                div()
                                    .max_w_full()
                                    .truncate()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .text_color(theme.text_tertiary)
                                    .child(attachment.name.clone()),
                            ),
                        ),
                );
            }
            if let Some(preview_file) = preview_file.clone() {
                tile = tile
                    .cursor_default()
                    .hover(|style| style.bg(theme.overlay))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_attachment_file(preview_file.clone(), cx);
                        cx.stop_propagation();
                    }));
            }
            let key_menu = menu.clone();
            let key_image = attachment_image.clone();
            let key_name = attachment.name.clone();
            let key_path = attachment.path.clone();
            let is_image = attachment.is_image;
            let key_file = preview_file;
            tile = tile.on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if is_image
                    && matches!(key, "enter" | "space")
                    && let Some(key_image) = key_image.as_ref()
                {
                    this.open_image_preview(
                        key_image.clone(),
                        key_name.clone(),
                        Some(key_path.clone()),
                        window,
                        cx,
                    );
                    cx.stop_propagation();
                } else if !event.keystroke.modifiers.modified()
                    && matches!(key, "enter" | "space")
                    && let Some(preview_file) = key_file.as_ref()
                {
                    this.open_attachment_file(preview_file.clone(), cx);
                    cx.stop_propagation();
                } else if key == "f10" && event.keystroke.modifiers.shift {
                    key_menu.open_context_menu(window, cx);
                    cx.stop_propagation();
                }
            }));
            let tile = tile.child(
                div()
                    .id(SharedString::from(format!(
                        "composer-attachment-remove-{index}"
                    )))
                    .absolute()
                    .top(px(3.0))
                    .right(px(3.0))
                    .w(px(16.0))
                    .h(px(16.0))
                    .tab_index(0)
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_default()
                    .bg(theme.canvas.opacity(0.8))
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .hover(|element| element.bg(theme.canvas.opacity(0.95)))
                    .active(|element| element.opacity(0.8))
                    .child(icon("icons/x.svg", 9.0, theme.text_secondary))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if index < this.composer_attachments.len() {
                            this.composer_attachments.remove(index);
                            this.schedule_composer_draft_save(cx);
                            cx.notify();
                        }
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            if index < this.composer_attachments.len() {
                                this.composer_attachments.remove(index);
                                this.schedule_composer_draft_save(cx);
                                cx.notify();
                            }
                            cx.stop_propagation();
                        }
                    })),
            );
            let reveal_path = attachment.path.clone();
            let share_weak = cx.entity().downgrade();
            let share_surface_source = surface_source.clone();
            row = row.child(context_menu(
                tile,
                SharedString::from(format!("composer-attachment-{index}-context-menu")),
                &menu,
                move |cx| {
                    let mut items = image_preview::attachment_menu_items(
                        reveal_path.clone(),
                        can_reveal,
                    );
                    items.extend(
                        share_weak
                            .read_with(cx, |this, cx| {
                                this.share_live_menu_items(
                                    share_surface_source.clone(),
                                    share_weak.clone(),
                                    cx,
                                )
                            })
                            .unwrap_or_default(),
                    );
                    items
                },
            ));
        }
        row
    }

    fn share_live_menu_items(
        &self,
        surface_source: Option<ComposerSurfaceSource>,
        weak: WeakEntity<Self>,
        cx: &App,
    ) -> Vec<MenuItem> {
        let Some(source) = surface_source else {
            return Vec::new();
        };
        let Some(session) = self.selected_session() else {
            return Vec::new();
        };
        if session.side_chat.is_some() || session.subagent.is_some() {
            return Vec::new();
        }
        let panel = self.right_panel.read(cx);
        let (surface_id, is_browser, live, origin_changed, current_origin, surface_label) =
            match source {
                ComposerSurfaceSource::Browser { tab_id, origin } => {
                    let live = panel.has_live_surface(&right_panel::RightPanelSurface::Browser(tab_id));
                    let (cur_origin, pending_cross_origin, has_failure) = panel
                        .browsers
                        .get(&tab_id)
                        .map(|b| {
                            let bv = b.read(cx);
                            (
                                bv.committed_origin(),
                                bv.has_pending_cross_origin_navigation(),
                                bv.has_load_failure(),
                            )
                        })
                        .unwrap_or((None, false, false));
                    let origin_changed = live
                        && (origin.is_none()
                            || cur_origin.is_none()
                            || pending_cross_origin
                            || has_failure
                            || origin != cur_origin);
                    let label = panel
                        .browsers
                        .get(&tab_id)
                        .and_then(|b| b.read(cx).tab_label())
                        .unwrap_or_else(|| tr!("right_panel.browser"));
                    (tab_id, true, live, origin_changed, cur_origin, label)
                }
                ComposerSurfaceSource::Terminal { terminal_id } => {
                    let live =
                        panel.has_live_surface(&right_panel::RightPanelSurface::Terminal(terminal_id));
                    let label = panel
                        .terminals
                        .get(&terminal_id)
                        .map(|t| t.read(cx).title().to_owned())
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| tr!("right_panel.terminal"));
                    (terminal_id, false, live, false, None, label)
                }
            };

        let mut items = vec![MenuItem::Separator];
        if !live {
            items.push(
                MenuItem::new(tr!("composer.share_live"), |_, _| {})
                    .icon("icons/eye.svg")
                    .disabled(true),
            );
            items.push(MenuItem::Header(tr!("composer.share_live_unavailable").into()));
            return items;
        }
        if origin_changed {
            items.push(
                MenuItem::new(tr!("composer.share_live"), |_, _| {})
                    .icon("icons/eye.svg")
                    .disabled(true),
            );
            items.push(MenuItem::Header(
                tr!("composer.share_live_origin_changed").into(),
            ));
            return items;
        }

        let session_id = session.id;
        let is_group = session.group_chat.is_some();
        let active_members: Vec<(Uuid, String)> = session
            .group_chat
            .as_ref()
            .map(|spec| {
                spec.active_members()
                    .map(|m| (m.session_id, m.name().to_owned()))
                    .collect()
            })
            .unwrap_or_default();

        items.push(
            MenuItem::submenu(tr!("composer.share_live"), move |_| {
                let mut sub = vec![MenuItem::Header(
                    tr!("composer.share_live_surface", surface = surface_label.clone()).into(),
                )];
                if let Some(ref origin) = current_origin {
                    sub.push(MenuItem::Header(
                        tr!("right_panel.share_origin_label", origin = origin).into(),
                    ));
                }
                if is_group {
                    sub.push(MenuItem::Header(
                        tr!("composer.share_live_group_note").into(),
                    ));
                    let all_ids: Vec<Uuid> = active_members.iter().map(|(id, _)| *id).collect();
                    let all_weak = weak.clone();
                    let all_label = surface_label.clone();
                    let all_origin = current_origin.clone();
                    sub.push(
                        MenuItem::new(tr!("right_panel.share_all_current_members"), move |_, cx| {
                            let all_ids = all_ids.clone();
                            let all_label = all_label.clone();
                            let all_origin = all_origin.clone();
                            let _ = all_weak.update(cx, |this, cx| {
                                this.right_panel.update(cx, |panel, cx| {
                                    panel.grant_surface_read(
                                        surface_id,
                                        is_browser,
                                        &all_ids,
                                        all_label,
                                        all_origin,
                                        cx,
                                    );
                                });
                            });
                        })
                        .icon("icons/eye.svg")
                        .disabled(active_members.is_empty()),
                    );
                    sub.push(MenuItem::Separator);
                    for (member_id, member_name) in &active_members {
                        let m_weak = weak.clone();
                        let m_id = *member_id;
                        let m_label = surface_label.clone();
                        let m_origin = current_origin.clone();
                        sub.push(MenuItem::new(member_name.clone(), move |_, cx| {
                            let m_label = m_label.clone();
                            let m_origin = m_origin.clone();
                            let _ = m_weak.update(cx, |this, cx| {
                                this.right_panel.update(cx, |panel, cx| {
                                    panel.grant_surface_read(
                                        surface_id,
                                        is_browser,
                                        &[m_id],
                                        m_label,
                                        m_origin,
                                        cx,
                                    );
                                });
                            });
                        }));
                    }
                } else {
                    let d_weak = weak.clone();
                    let d_label = surface_label.clone();
                    let d_origin = current_origin.clone();
                    sub.push(
                        MenuItem::new(tr!("right_panel.share_with_task"), move |_, cx| {
                            let d_label = d_label.clone();
                            let d_origin = d_origin.clone();
                            let _ = d_weak.update(cx, |this, cx| {
                                this.right_panel.update(cx, |panel, cx| {
                                    panel.grant_surface_read(
                                        surface_id,
                                        is_browser,
                                        &[session_id],
                                        d_label,
                                        d_origin,
                                        cx,
                                    );
                                });
                            });
                        })
                        .icon("icons/eye.svg"),
                    );
                }
                sub
            })
            .icon("icons/eye.svg"),
        );
        items
    }

    /// The pending follow-up queue rows for any session (main task, side chat,
    /// or subagent): optional extension status line, Pi pending steers, and
    /// each queued message with edit, steer/send, remove, and more controls.
    fn render_queued_messages_list(&self, session_id: Uuid, cx: &mut Context<Self>) -> Option<Div> {
        let session = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)?;
        let runtime = self.runtimes.get(&session_id);
        // Only Pi holds a steer until the running step finishes; elsewhere
        // acceptance is immediate and a row would only flash.
        let pending_steers = runtime
            .filter(|_| session.provider == ProviderKind::Pi)
            .map(|runtime| &runtime.pending_steers)
            .filter(|steers| !steers.is_empty());
        // Extension status lines (Pi's `ctx.ui.setStatus`) read as one quiet
        // footer line, like the CLI's own. Plain text: never markup.
        let status_line = runtime
            .filter(|_| super::streaming::session_shows_extension_ui(session))
            .map(|runtime| {
                runtime
                    .extension_status
                    .iter()
                    .map(|(_, text)| text.as_str())
                    .collect::<Vec<_>>()
                    .join("  ·  ")
            })
            .filter(|line| !line.is_empty());
        if session.queued_messages.is_empty() && pending_steers.is_none() && status_line.is_none() {
            return None;
        }
        let theme = Theme::current(cx);
        let steerable = self.session_can_steer(session);
        let sendable = self.session_can_send_queued_now(session);
        let mut list = div().flex().flex_col().py(px(4.0));
        if let Some(status_line) = status_line {
            list = list.child(
                div()
                    .h(px(26.0))
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(status_line)),
                    ),
            );
        }
        // Steers the provider has queued but not yet folded into the turn.
        // Status, not a control: icon and text say what is happening, and
        // Stop returns them to the queue below.
        for (index, steer) in pending_steers.into_iter().flatten().enumerate() {
            let visible = steer.display_content.as_deref().unwrap_or(&steer.prompt);
            let raw_content = if visible.trim().is_empty() {
                steer
                    .attachments
                    .iter()
                    .map(|attachment| attachment.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                visible.to_owned()
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!(
                        "pending-steer-{session_id}-{index}"
                    )))
                    .h(px(30.0))
                    .pl(px(12.0))
                    .pr(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_default()
                    .child(icon(
                        "icons/corner-down-right.svg",
                        12.0,
                        theme.text_tertiary,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(single_line_label(&raw_content))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_tertiary)
                            .child(tr!("composer.steer_pending")),
                    ),
            );
        }
        for message in &session.queued_messages {
            let message_id = message.id;
            let raw_content = if message.visible_content().trim().is_empty() {
                message
                    .attachments
                    .iter()
                    .map(|attachment| attachment.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                message.visible_content().to_owned()
            };
            // The row is a fixed-height single line; hard breaks in pasted
            // multi-line text would render as extra lines and spill out of it.
            let content = single_line_label(&raw_content);
            let primary_action = if steerable {
                Some((
                    "icons/corner-down-right.svg",
                    tr!("composer.steer"),
                    tr!("composer.steer_current"),
                ))
            } else if sendable {
                Some((
                    "icons/arrow-up.svg",
                    tr!("side_chat.send"),
                    tr!("composer.send_now"),
                ))
            } else {
                None
            };
            let action_control = primary_action.map(|(icon_path, label, tooltip)| {
                let focus = self.transcript_control_focus(
                    format!("queued-message-steer-{message_id}"),
                    cx,
                );
                div()
                    .id(SharedString::from(format!(
                        "queued-message-steer-{message_id}"
                    )))
                    .track_focus(&focus)
                    .h(px(24.0))
                    .px(px(7.0))
                    .rounded(px(6.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_default()
                    .tab_index(0)
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .hover(|element| element.bg(theme.overlay_strong))
                    .active(|element| element.opacity(0.8))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_secondary)
                    .child(icon(icon_path, 11.0, theme.text_secondary))
                    .child(label)
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.steer_queued_message(session_id, message_id, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.steer_queued_message(session_id, message_id, cx);
                            cx.stop_propagation();
                        }
                    }))
            });
            let menu_handle = self.menu_handle(format!("queued-message-menu-{message_id}"), cx);
            let menu_open = menu_handle.is_open();
            let weak = cx.entity().downgrade();
            let more_control = dropdown_menu(
                div()
                    .id(SharedString::from(format!(
                        "queued-message-more-{message_id}"
                    )))
                    .w(px(24.0))
                    .h(px(24.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_default()
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .when(menu_open, |element| element.bg(theme.overlay_strong))
                    .hover(|element| element.bg(theme.overlay_strong))
                    .active(|element| element.opacity(0.8))
                    .child(icon("icons/ellipsis.svg", 12.5, theme.text_secondary)),
                SharedString::from(format!("queued-message-more-menu-{message_id}")),
                &menu_handle,
                MenuAlign::BelowRight,
                move |_| {
                    let edit_weak = weak.clone();
                    let remove_weak = weak.clone();
                    vec![
                        MenuItem::new(tr!("composer.edit_in_composer"), move |window, cx| {
                            let _ = edit_weak.update(cx, |this, cx| {
                                this.edit_queued_message(session_id, message_id, window, cx);
                            });
                        })
                        .icon("icons/pencil.svg"),
                        MenuItem::new(tr!("composer.remove_followup"), move |_, cx| {
                            let _ = remove_weak.update(cx, |this, cx| {
                                this.remove_queued_message(session_id, message_id, cx);
                            });
                        })
                        .icon("icons/trash.svg")
                        .destructive(),
                    ]
                },
            );
            let row_focus =
                self.transcript_control_focus(format!("queued-message-{message_id}"), cx);
            let remove_focus =
                self.transcript_control_focus(format!("queued-message-remove-{message_id}"), cx);
            list = list.child(
                div()
                    .id(SharedString::from(format!("queued-message-{message_id}")))
                    .track_focus(&row_focus)
                    .h(px(30.0))
                    .mx(px(4.0))
                    .pl(px(8.0))
                    .pr(px(2.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_default()
                    .tab_index(0)
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .hover(|element| element.bg(theme.overlay))
                    .tooltip(Tooltip::text(tr!("composer.edit_in_composer")))
                    .child(icon("icons/queue.svg", 12.0, theme.text_tertiary))
                    // A queued group reply names the one member it goes to.
                    .when_some(message.reply_to.as_ref(), |row, reply| {
                        row.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(icon("icons/ant/reply.svg", 11.0, theme.text_tertiary))
                                .child(SharedString::from(reply.name.clone())),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text)
                            .child(SharedString::from(content)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .children(action_control)
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "queued-message-remove-{message_id}"
                                    )))
                                    .track_focus(&remove_focus)
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_default()
                                    .tab_index(0)
                                    .focus_visible(|style| {
                                        style.border_1().border_color(theme.accent)
                                    })
                                    .hover(|element| element.bg(theme.overlay_strong))
                                    .active(|element| element.opacity(0.8))
                                    .child(icon("icons/trash.svg", 12.0, theme.text_secondary))
                                    .tooltip(Tooltip::text(tr!("composer.remove_followup")))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.remove_queued_message(session_id, message_id, cx);
                                    }))
                                    .on_key_down(cx.listener(
                                        move |this, event: &KeyDownEvent, _, cx| {
                                            if matches!(
                                                event.keystroke.key.as_str(),
                                                "enter" | "space"
                                            ) {
                                                this.remove_queued_message(
                                                    session_id, message_id, cx,
                                                );
                                                cx.stop_propagation();
                                            }
                                        },
                                    )),
                            )
                            .child(more_control),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_queued_message(session_id, message_id, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.edit_queued_message(session_id, message_id, window, cx);
                            cx.stop_propagation();
                        }
                    })),
            );
        }
        Some(list)
    }

    /// The pending follow-up queue between the transcript and the composer: a
    /// single card tucked against the composer's top edge, one row per queued
    /// message. A row pulls its text back into the composer on click and
    /// carries steer/remove/more controls on the right.
    pub(super) fn render_queued_messages(&self, cx: &mut Context<Self>) -> Option<Div> {
        let session_id = self.state.selected_session?;
        let list = self.render_queued_messages_list(session_id, cx)?;
        let theme = Theme::current(cx);
        Some(
            div().flex_none().px(px(20.0)).child(
                div()
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .px(px(14.0))
                    .child(
                        div()
                            .rounded_tl(px(12.0))
                            .rounded_tr(px(12.0))
                            .border_t_1()
                            .border_l_1()
                            .border_r_1()
                            .border_color(theme.border)
                            .bg(theme.composer)
                            .child(list),
                    ),
            ),
        )
    }

    /// The pending follow-up queue tucked against a side chat or subagent
    /// composer's top edge in the right panel.
    pub(super) fn render_side_chat_queued_messages(
        &self,
        session_id: Uuid,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let list = self.render_queued_messages_list(session_id, cx)?;
        let theme = Theme::current(cx);
        Some(
            div().flex_none().px(px(8.0)).child(
                div()
                    .rounded_tl(px(10.0))
                    .rounded_tr(px(10.0))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(theme.border_strong)
                    .bg(theme.composer)
                    .child(list),
            ),
        )
    }

    pub(super) fn render_composer(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let session = self.selected_session();
        let preparing = session.is_some_and(|session| {
            self.submission_preparations.contains(&session.id)
                || self.response_fork_preparations.contains_key(&session.id)
        });
        let submit_action =
            composer_submit_action(session.is_some_and(AgentSession::is_busy), preparing);
        let group = session.is_some_and(AgentSession::is_group);
        self.sync_group_composer_placeholder(group, cx);
        let group_note = group.then(|| self.render_group_composer_note(cx));
        let group_note_absent = group_note.is_none();
        let escape_stop_armed = session.is_some_and(|session| {
            self.escape_stop_confirmation
                .is_armed_for_session(session, Instant::now())
        });
        let has_draft = !self.composer.read(cx).content(cx).trim().is_empty()
            || !self.composer_attachments.is_empty();
        // With no provider to run it, a draft has nowhere to go. The button
        // reads as unavailable and the submission path refuses too, so
        // `enter` cannot slip past a disabled control.
        let no_providers = self.model_picker_has_no_providers();
        let attaching_session = !self.session_link_imports.is_empty()
            && session.is_some_and(|session| {
                let owner = crate::persistence::ComposerDraftKey::for_session(session);
                self.session_link_imports
                    .iter()
                    .any(|(_, draft)| *draft == owner)
            });
        let can_send = has_draft && !no_providers && !attaching_session;
        let history_position = self.composer_history_position(cx);
        // A recalled prompt may open with `/` or `@`; while it is being
        // browsed the arrows belong to history, so the popup stays closed.
        let (autocomplete, autocomplete_actionable) = match history_position
            .is_none()
            .then(|| self.render_composer_autocomplete(window, cx))
            .flatten()
        {
            Some((element, actionable)) => (Some(element), actionable),
            None => (None, false),
        };
        let history_available = !autocomplete_actionable && self.composer_history_available(cx);
        let autocomplete_loading = autocomplete.is_some() && !autocomplete_actionable;
        let prediction_text = self
            .active_composer_prediction(autocomplete.is_some(), cx)
            .map(|(_, text)| SharedString::from(text.to_owned()));
        let prediction_available = prediction_text.is_some();
        let composer_key_context = composer_card_key_context(
            autocomplete_actionable,
            autocomplete_loading,
            history_available,
            prediction_available,
        );
        self.composer.update(cx, |input, cx| {
            input.set_prediction(prediction_text.clone(), cx);
        });
        // Files dragged in from the OS light the card up as a drop target and
        // stage as attachment chips. The wash arrives pre-blended because a
        // drag-over refinement replaces the card's fill rather than
        // compositing over it.
        let drop_wash = theme.composer.blend(theme.overlay_strong);
        let drop_ring = theme.accent.opacity(0.7);
        div().flex_none().px(px(20.0)).child(
            composer_card(self.composer_focus(cx), &self.transcript_focus)
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .mx_auto()
                .rounded(px(13.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.composer)
                // Horizontal insets live on each row (and inside the field's
                // scroll viewport, via `padding_x`) rather than on the card,
                // so the field's overlay scrollbar can hug the card's edge.
                .py(px(10.0))
                .drag_over::<ExternalPaths>(move |style, _, _, _| {
                    style.bg(drop_wash).border_color(drop_ring)
                })
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.stage_dropped_files(paths, window, cx);
                }))
                // Anchor for the bounds probe the autocomplete popup aligns to.
                .relative()
                .child(super::autocomplete::composer_card_bounds_probe(
                    self.composer_autocomplete.card_bounds_cell(),
                ))
                .when_some(composer_key_context, |card, context| card.key_context(context))
                // Only while the popup has selectable rows: the key context
                // routes arrows, `enter`, `tab` and `escape` here as actions,
                // out from under the focused field. The loading state takes
                // only Escape, so it can dismiss without swallowing input.
                .when(autocomplete_actionable, |card| {
                    card.on_action(cx.listener(|this, _: &SelectNextEntry, window, cx| {
                        this.move_autocomplete_highlight("down", window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &SelectPreviousEntry, window, cx| {
                        this.move_autocomplete_highlight("up", window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &ConfirmEntry, window, cx| {
                        this.accept_autocomplete(None, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &DismissMenu, _, cx| {
                        this.dismiss_autocomplete(cx);
                    }))
                })
                .when(autocomplete_loading, |card| {
                    card.on_action(cx.listener(|this, _: &DismissMenu, _, cx| {
                        this.dismiss_autocomplete(cx);
                    }))
                })
                .when(history_available && !autocomplete_loading, |card| {
                    card.on_action(cx.listener(|this, _: &HistoryPrevious, _, cx| {
                        this.navigate_composer_history(true, cx);
                    }))
                    .on_action(cx.listener(|this, _: &HistoryNext, _, cx| {
                        this.navigate_composer_history(false, cx);
                    }))
                })
                .when(prediction_available && autocomplete.is_none(), |card| {
                    card.on_action(cx.listener(|this, _: &AcceptPrediction, _, cx| {
                        this.accept_composer_prediction(cx);
                    }))
                    .on_action(cx.listener(|this, _: &DismissPrediction, _, cx| {
                        this.dismiss_composer_prediction(cx);
                    }))
                })
                .children(autocomplete)
                .children(history_position.map(|(current, total)| {
                    div()
                        .px(px(14.0))
                        .pb(px(6.0))
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(16.0))
                        .text_color(theme.text_secondary)
                        .child(tr!(
                            "composer.history_position",
                            current = current,
                            total = total
                        ))
                }))
                .children(group.then(|| self.render_group_reply_target(cx)).flatten())
                .when(!self.composer_attachments.is_empty(), |card| {
                    card.child(self.render_composer_attachments(cx))
                })
                .child(
                    div()
                        .relative()
                        .pt(px(2.0))
                        .child(self.composer.clone())
                        .when(prediction_available, |row| {
                            row.child(
                                div()
                                    .id("composer-prediction-tab-badge")
                                    .absolute()
                                    .right(px(12.0))
                                    .top(px(3.0))
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(theme.border_strong)
                                    .bg(theme.raised)
                                    .text_size(sp(10.5))
                                    .line_height(sp(14.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_secondary)
                                    .cursor_pointer()
                                    .hover(|style| style.text_color(theme.text))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.accept_composer_prediction(cx);
                                        }),
                                    )
                                    .child(tr!("composer_predictions.tab_badge")),
                            )
                        }),
                )
                .child(
                    div()
                        .mt(px(8.0))
                        .px(px(10.0))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(14.0))
                        // A group's provider, model and access belong to its
                        // members; its composer only addresses them.
                        .when_some(group_note, |row, note| row.child(note))
                        .when(group_note_absent, |row| {
                            row.child(self.render_provider_model_control(cx))
                                .children(self.render_model_traits_control(cx))
                                .child(self.render_access_control(cx))
                                .children(self.render_plan_mode_control(cx))
                                .children(self.render_goal_control(cx))
                        })
                        .child(div().flex_1())
                        .child(match submit_action {
                            ComposerSubmitAction::Preparing => div()
                                .id("send-or-stop")
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_default()
                                .bg(theme.overlay_strong)
                                .child(motion::spin(icon(
                                    "icons/loader-circle.svg",
                                    15.0,
                                    theme.text_secondary,
                                )))
                                .tooltip(Tooltip::text(tr!("composer.preparing_task"))),
                            ComposerSubmitAction::Stop => div()
                                .id("working-actions")
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("send-or-stop")
                                        .w(px(26.0))
                                        .h(px(26.0))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_default()
                                        .bg(theme.overlay_strong)
                                        .hover(|element| element.bg(theme.danger_soft))
                                        .active(|element| element.opacity(0.8))
                                        .when(escape_stop_armed, |element| {
                                            element.child(
                                                div()
                                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text)
                                                    .child("Esc"),
                                            )
                                        })
                                        .when(!escape_stop_armed, |element| {
                                            element.child(icon("icons/stop.svg", 18.0, theme.text))
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_turn(cx);
                                        })),
                                )
                                .when(can_send, |element| {
                                    element.child(
                                        div()
                                            .id("queue-follow-up")
                                            .w(px(26.0))
                                            .h(px(26.0))
                                            .rounded_full()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_default()
                                            .bg(theme.inverse)
                                            .hover(|element| element.opacity(0.9))
                                            .active(|element| element.opacity(0.8))
                                            .child(icon(
                                                "icons/arrow-up.svg",
                                                16.0,
                                                theme.on_inverse,
                                            ))
                                            .tooltip(Tooltip::text(tr!("composer.queue_followup")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let prompt =
                                                    this.composer.read(cx).content(cx).to_owned();
                                                let tokens =
                                                    this.composer.read(cx).atoms(cx).to_vec();
                                                if let Some(submission) = this
                                                    .submission_with_attachments(
                                                        &prompt, &tokens, cx,
                                                    )
                                                {
                                                    this.composer
                                                        .update(cx, |input, cx| input.clear(cx));
                                                    this.submit_composer_submission(submission, cx);
                                                }
                                            })),
                                    )
                                }),
                            ComposerSubmitAction::Send => div()
                                .id("send-or-stop")
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(if can_send {
                                    theme.inverse
                                } else {
                                    theme.overlay_strong
                                })
                                .when(can_send, |element| {
                                    element
                                        .cursor_default()
                                        .hover(|element| element.opacity(0.9))
                                        .active(|element| element.opacity(0.8))
                                })
                                .child(icon(
                                    "icons/arrow-up.svg",
                                    16.0,
                                    if can_send {
                                        theme.on_inverse
                                    } else {
                                        theme.text_ghost
                                    },
                                ))
                                // Says why the button is dead, for the case
                                // the draft is ready and the machine is not.
                                .when(no_providers, |element| {
                                    element.tooltip(Tooltip::text(tr!("composer.no_providers")))
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let prompt = this.composer.read(cx).content(cx).to_owned();
                                    let tokens = this.composer.read(cx).atoms(cx).to_vec();
                                    if let Some(submission) =
                                        this.submission_with_attachments(&prompt, &tokens, cx)
                                    {
                                        this.composer.update(cx, |input, cx| input.clear(cx));
                                        this.submit_composer_submission(submission, cx);
                                    }
                                })),
                        }),
                ),
        )
    }

    fn render_branch_selector(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::current(cx);
        let session = self.selected_session()?;
        let workspace = session.workspace.clone();
        let workspace_path = self.workspace_path_for_session(session)?.to_path_buf();
        self.selected_project()
            .filter(|project| !project.is_projectless())?;
        let branch_enabled = !session.is_busy() && !self.branch_operation_pending;
        let planned_worktree = matches!(workspace, SessionWorkspace::NewWorktree { .. });
        let snapshot = self.branch_snapshot_for_workspace(&workspace_path, cx)?;
        let selected_branch = match &workspace {
            SessionWorkspace::Local => snapshot.display_branch().map(str::to_owned),
            SessionWorkspace::NewWorktree { base_branch } => base_branch
                .clone()
                .or_else(|| snapshot.default_branch.clone())
                .or_else(|| snapshot.display_branch().map(str::to_owned)),
            SessionWorkspace::Worktree { branch, .. } => snapshot
                .current
                .clone()
                .or_else(|| Some(branch.clone()))
                .or_else(|| snapshot.detached_head.clone()),
        }
        .unwrap_or_else(|| tr!("branches.detached_head"));

        let weak = cx.entity().downgrade();
        let search = self.branch_search.clone();
        let search_focus = search.read(cx).focus_handle(cx);
        let handle = {
            let toggle_weak = weak.clone();
            let reset_search = search.clone();
            let picker_focus = search_focus.clone();
            self.menu_handle_with(BRANCH_PICKER_MENU_ID, cx, move |open, window, cx| {
                let _ = toggle_weak.update(cx, |this, cx| {
                    if open {
                        this.branch_picker_highlight = None;
                        reset_search.update(cx, |input, cx| {
                            input.set_placeholder(tr!("input.search_branches"), cx);
                            input.clear(cx);
                        });
                        this.refresh_selected_branch_snapshot(cx);
                    } else {
                        let focus = this.composer_focus(cx);
                        window.focus(&focus, cx);
                    }
                    cx.notify();
                });
                if open {
                    let picker_focus = picker_focus.clone();
                    window.on_next_frame(move |window, _| {
                        window.on_next_frame(move |window, cx| window.focus(&picker_focus, cx));
                    });
                }
            })
        };

        let trigger = MenuChip::new("workspace-branch")
            .icon("icons/git-branch.svg", theme.text_tertiary)
            .label(if self.branch_operation_pending {
                tr!("branches.switching")
            } else {
                selected_branch.clone()
            })
            .caret(false)
            .disabled(!branch_enabled)
            .selected(branch_enabled && handle.is_open())
            .max_w(px(210.0));
        if !branch_enabled {
            return Some(trigger.into_any_element());
        }

        let normalized_query = self
            .branch_search
            .read(cx)
            .content()
            .trim()
            .to_ascii_lowercase();
        let visible_branches = Rc::new(if handle.is_open() {
            visible_branch_entries(&snapshot.branches, &selected_branch, &normalized_query)
        } else {
            Vec::new()
        });
        let actions = Rc::new(
            visible_branches
                .iter()
                .filter(|branch| planned_worktree || !branch.checked_out_elsewhere)
                .map(|branch| BranchPickerAction::Checkout(branch.name.clone()))
                .collect::<Vec<_>>(),
        );
        let highlight = self
            .branch_picker_highlight
            .filter(|index| *index < actions.len());
        if handle.is_open() {
            self.sync_branch_picker_rows(&visible_branches);
        }
        let branch_list = self.branch_picker_list_state.clone();

        Some(popover(
            trigger,
            &handle,
            MenuAlign::AboveLeft,
            move |popover, _window, _cx| {
                let popover = popover.clone();
                let next_actions = actions.clone();
                let previous_actions = actions.clone();
                let confirm_actions = actions.clone();
                let next_weak = weak.clone();
                let previous_weak = weak.clone();
                let confirm_weak = weak.clone();
                let confirm_popover = popover.clone();

                let body = {
                    let rows = if visible_branches.is_empty() {
                        div()
                            .id("branch-picker-list-empty")
                            .h(px(64.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_ghost)
                            .child(tr!("branches.none_found"))
                            .into_any_element()
                    } else {
                        let list_branches = visible_branches.clone();
                        let list_actions = actions.clone();
                        let list_selected_branch = selected_branch.clone();
                        let list_weak = weak.clone();
                        let list_popover = popover.clone();
                        let height =
                            (visible_branches.len() as f32 * BRANCH_PICKER_ROW_HEIGHT).min(260.0);
                        div()
                            .id("branch-picker-list")
                            .w_full()
                            .h(px(height))
                            .flex_none()
                            .px(px(4.0))
                            .child(
                                list(branch_list.clone(), move |index, _window, _cx| {
                                    let Some(branch) = list_branches.get(index) else {
                                        return div().into_any_element();
                                    };
                                    let selected = branch.name == list_selected_branch;
                                    let disabled =
                                        branch.checked_out_elsewhere && !planned_worktree;
                                    let highlighted = highlight
                                        .and_then(|index| list_actions.get(index))
                                        .is_some_and(|action| {
                                            matches!(
                                                action,
                                                BranchPickerAction::Checkout(name)
                                                    if name == &branch.name
                                            )
                                        });
                                    let color = if disabled {
                                        theme.text_ghost
                                    } else {
                                        theme.text
                                    };
                                    let row = div()
                                        .id(SharedString::from(format!(
                                            "branch-row-{}",
                                            branch.name
                                        )))
                                        .w_full()
                                        .h(px(BRANCH_PICKER_ROW_HEIGHT))
                                        .px(px(8.0))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .cursor_default()
                                        .when(highlighted, |element| {
                                            element.bg(theme.overlay_strong)
                                        })
                                        .when(!disabled, |element| {
                                            element
                                                .hover(|element| element.bg(theme.overlay))
                                                .active(|element| element.opacity(0.85))
                                        })
                                        .child(icon("icons/git-branch.svg", 12.0, color))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .truncate()
                                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                                .line_height(sp(15.0))
                                                .text_color(color)
                                                .child(SharedString::from(branch.name.clone())),
                                        )
                                        .when(selected, |element| {
                                            element.child(icon(
                                                "icons/check.svg",
                                                11.0,
                                                theme.text_secondary,
                                            ))
                                        });
                                    if disabled {
                                        row.into_any_element()
                                    } else {
                                        let branch_name = branch.name.clone();
                                        let select_weak = list_weak.clone();
                                        let select_popover = list_popover.clone();
                                        row.on_click(move |_, window, cx| {
                                            let should_close = select_weak
                                                .update(cx, |this, cx| {
                                                    this.choose_workspace_branch(
                                                        branch_name.clone(),
                                                        cx,
                                                    )
                                                })
                                                .unwrap_or(false);
                                            if should_close {
                                                select_popover.close(window, cx);
                                                window.refresh();
                                            }
                                        })
                                        .into_any_element()
                                    }
                                })
                                .size_full(),
                            )
                            .into_any_element()
                    };

                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(px(52.0))
                                .px(px(12.0))
                                .pt(px(10.0))
                                .pb(px(8.0))
                                .flex_none()
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(34.0))
                                        .px(px(10.0))
                                        .rounded(px(9.0))
                                        .bg(theme.composer)
                                        .flex()
                                        .items_center()
                                        .child(div().flex_1().min_w_0().child(search.clone())),
                                ),
                        )
                        .child(
                            div()
                                .px(px(14.0))
                                .pt(px(3.0))
                                .pb(px(7.0))
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_tertiary)
                                .child(tr!("branches.title")),
                        )
                        .child(rows)
                        .child(div().h(px(4.0)))
                        .into_any_element()
                };

                div()
                    .w(px(240.0))
                    .max_h(px(390.0))
                    .rounded(px(13.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.raised)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_action(move |_: &SelectNextEntry, _, cx| {
                        let _ = next_weak.update(cx, |this, cx| {
                            this.move_branch_picker_highlight("down", &next_actions, cx);
                        });
                    })
                    .on_action(move |_: &SelectPreviousEntry, _, cx| {
                        let _ = previous_weak.update(cx, |this, cx| {
                            this.move_branch_picker_highlight("up", &previous_actions, cx);
                        });
                    })
                    .on_action(move |_: &ConfirmEntry, window, cx| {
                        let should_close = confirm_weak
                            .update(cx, |this, cx| {
                                this.confirm_branch_picker_action(&confirm_actions, cx)
                            })
                            .unwrap_or(false);
                        if should_close {
                            confirm_popover.close(window, cx);
                            window.refresh();
                        }
                    })
                    .child(body)
                    .into_any_element()
            },
        ))
    }

    pub(super) fn render_workspace_footer(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let automation_session_id = self
            .selected_session()
            .filter(|session| session.is_automation())
            .map(|session| session.id);
        let usage_meter = self.render_usage_meter(cx);
        if let Some(session_id) = automation_session_id {
            let focus = self.transcript_control_focus(
                format!("automation-footer-chip-{session_id}"),
                cx,
            );
            let chip = div()
                .id("workspace-automation-chip")
                .role(gpui::Role::Button)
                .track_focus(&focus)
                .tab_index(0)
                .h(px(22.0))
                .px(px(7.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .gap(px(5.0))
                .cursor_default()
                .text_color(theme.text_tertiary)
                .hover(|style| style.bg(theme.overlay).text_color(theme.text_secondary))
                .active(|style| style.bg(theme.overlay_strong))
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .on_activation(cx, move |raku, window, cx| {
                    raku.open_edit_automation_dialog(session_id, window, cx);
                })
                .child(icon("icons/ant/alarm-clock.svg", 13.0, theme.text_tertiary))
                .child(tr_cow!("automation.title"));
            return div()
                .flex_none()
                .px(px(20.0))
                .pb(px(8.0))
                .pt(px(4.0))
                .child(
                    div()
                        .w_full()
                        .max_w(px(CONTENT_MAX_WIDTH))
                        .mx_auto()
                        .h(px(28.0))
                        .pl(px(10.0))
                        .pr(px(10.0))
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .tab_index(0)
                        .tab_group()
                        .tab_stop(false)
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(14.0))
                        .child(chip)
                        .child(div().flex_1())
                        .children(usage_meter),
                );
        }
        // Where the task runs. A task in a worktree shows the fork so it
        // never reads as the ordinary checkout.
        let location_icon = if self
            .selected_session()
            .is_some_and(|session| session.workspace.is_worktree())
        {
            "icons/fork.svg"
        } else if self.selected_project().is_some_and(Project::is_projectless) {
            "icons/folder-dashed.svg"
        } else {
            "icons/folder.svg"
        };
        let project_selector = {
            let project_handle = self.project_picker_handle(cx);
            self.render_project_picker(
                MenuChip::new("workspace-project")
                    .icon(location_icon, theme.text_tertiary)
                    .label(self.project_picker_label())
                    .caret(false)
                    .selected(project_handle.is_open())
                    .max_w(px(220.0)),
                &project_handle,
                cx,
            )
        };
        let branch_selector = self.render_branch_selector(cx);
        div()
            .flex_none()
            .px(px(20.0))
            .pb(px(8.0))
            .pt(px(4.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .h(px(28.0))
                    // The chip contributes 7px, lining its icon up with the
                    // composer's 10px padding plus the controls' 7px inset.
                    .pl(px(10.0))
                    .pr(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .tab_index(0)
                    .tab_group()
                    .tab_stop(false)
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(14.0))
                    .child(project_selector)
                    .children(branch_selector)
                    .child(div().flex_1())
                    .children(usage_meter),
            )
    }
}

/// Branches matching the search, with the selected branch pinned first and
/// every other row sorted by name. Disabled worktree-owned rows stay in the
/// result; the UI needs to explain why Git cannot switch to them.
pub(super) fn visible_branch_entries(
    branches: &[crate::git_branch::BranchEntry],
    selected_branch: &str,
    normalized_query: &str,
) -> Vec<crate::git_branch::BranchEntry> {
    let normalized_query = normalized_query.to_ascii_lowercase();
    let mut visible = branches
        .iter()
        .filter(|branch| {
            normalized_query
                .split_whitespace()
                .all(|token| branch.name.to_ascii_lowercase().contains(token))
        })
        .cloned()
        .collect::<Vec<_>>();
    visible.sort_by(|left, right| {
        let left_selected = left.name == selected_branch;
        let right_selected = right.name == selected_branch;
        right_selected
            .cmp(&left_selected)
            .then_with(|| left.name.cmp(&right.name))
    });
    visible
}

/// The mention a dropped file submits: relative to the project root when the
/// file is inside it, absolute otherwise, directories with a trailing slash —
/// the same form the `@` autocomplete inserts. Dropping the root itself keeps
/// the absolute path rather than producing an empty mention.
// Base64 keeps the authenticated JSON transport browser-compatible but adds
// one third of wire overhead. Stay comfortably below tungstenite's default
// message limit until uploads move to a streaming content endpoint.
/// Composer attachment tiles share this height; non-image chips are square.
const COMPOSER_ATTACHMENT_SIZE: f32 = 64.0;
/// A wider image is cropped to this width instead of shrinking.
const COMPOSER_IMAGE_ATTACHMENT_MAX_WIDTH: f32 = 128.0;

const MAX_ATTACHMENT_BYTES: u64 = raku_client::attachments::MAX_ATTACHMENT_BYTES as u64;

/// Reads a client-local drop into an upload payload. This is the explicit
/// client/daemon boundary: none of these source paths are persisted or handed
/// to a provider.
fn attachment_upload_from_path(
    source: &Path,
) -> anyhow::Result<(
    String,
    raku_client::attachments::AttachmentUpload,
    Option<Vec<u8>>,
)> {
    let metadata = std::fs::symlink_metadata(source)
        .with_context(|| format!("could not read attachment {}", source.display()))?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "symbolic-link attachments are not supported: {}",
            source.display()
        );
    }
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("attachment has no file name: {}", source.display()))?
        .to_owned();
    if metadata.is_file() {
        if metadata.len() > MAX_ATTACHMENT_BYTES {
            anyhow::bail!("attachment is larger than 32 MB: {}", source.display());
        }
        let bytes = std::fs::read(source)
            .with_context(|| format!("could not read attachment {}", source.display()))?;
        let is_image = is_image_attachment_path(source);
        return Ok((
            name,
            raku_client::attachments::AttachmentUpload::File {
                data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            },
            is_image.then_some(bytes),
        ));
    }
    if !metadata.is_dir() {
        anyhow::bail!(
            "attachment is not a file or directory: {}",
            source.display()
        );
    }

    let mut pending = vec![source.to_path_buf()];
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).with_context(|| {
            format!(
                "could not read attachment directory {}",
                directory.display()
            )
        })? {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            if entries.len() >= raku_client::attachments::MAX_ATTACHMENT_FILES {
                anyhow::bail!(
                    "attachment directory contains more than {} files",
                    raku_client::attachments::MAX_ATTACHMENT_FILES
                );
            }
            total_bytes = total_bytes.saturating_add(metadata.len());
            if total_bytes > MAX_ATTACHMENT_BYTES {
                anyhow::bail!("attachment directory is larger than 32 MB");
            }
            let relative_path = path
                .strip_prefix(source)
                .context("attachment entry escaped its source directory")?
                .to_path_buf();
            let bytes = std::fs::read(&path)
                .with_context(|| format!("could not read attachment {}", path.display()))?;
            entries.push(raku_client::attachments::AttachmentUploadEntry {
                relative_path,
                data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            });
        }
    }
    Ok((
        name,
        raku_client::attachments::AttachmentUpload::Directory { entries },
        None,
    ))
}

#[cfg(test)]
pub(super) fn dropped_file_mention(
    root: Option<&std::path::Path>,
    path: &std::path::Path,
    is_dir: bool,
) -> String {
    let mention = root
        .and_then(|root| path.strip_prefix(root).ok())
        .filter(|relative| !relative.as_os_str().is_empty())
        .unwrap_or(path)
        .display()
        .to_string();
    if is_dir && !mention.ends_with('/') {
        format!("{mention}/")
    } else {
        mention
    }
}

fn is_image_attachment_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "svg"
                    | "tif"
                    | "tiff"
                    | "ico"
                    | "pnm"
                    | "pbm"
                    | "pgm"
                    | "ppm"
            )
        })
}

/// The prompt a submission sends: the typed text plus one `@` mention per
/// staged attachment, appended at the end the way T3 Code appends dropped
/// files. `None` means there is nothing to send.
pub(super) fn merged_submission(prompt: &str, mentions: &[String]) -> Option<String> {
    let mentions = mentions
        .iter()
        .map(|mention| format!("@{mention}"))
        .collect::<Vec<_>>()
        .join(" ");
    let prompt = prompt.trim();
    match (prompt.is_empty(), mentions.is_empty()) {
        (true, true) => None,
        (false, true) => Some(prompt.to_owned()),
        (true, false) => Some(mentions),
        (false, false) => Some(format!("{prompt} {mentions}")),
    }
}

/// Where the picker's keyboard cursor lands, wrapping at both ends.
///
/// `None` for `current` means the cursor has not moved yet, so `down` opens on
/// the first row and `up` on the last. `None` in the result means the key does
/// not navigate.
pub(super) fn next_picker_highlight(
    current: Option<usize>,
    len: usize,
    key: &str,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match key {
        "down" => Some(current.map_or(0, |index| (index + 1) % len)),
        "up" => Some(current.map_or(len - 1, |index| (index + len - 1) % len)),
        _ => None,
    }
}

/// The sidebar tabs the picker can land on, in rail order: favorites first,
/// then every installed provider a new session may use.
///
/// Shared by the rail's click gating and by `tab`'s cycle handler so the two
/// agree on which tabs are usable. A locked session keeps its own provider
/// usable even if it was switched off afterwards — disabling is for new work —
/// while every other provider drops out for the lock's duration.
pub(super) fn visible_picker_tabs(
    probes: &[ProviderProbe],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
) -> Vec<ModelPickerTab> {
    let mut tabs = vec![ModelPickerTab::Favorites];
    tabs.extend(ProviderKind::ALL.into_iter().filter_map(|kind| {
        let drawn = picker_rail_shows_provider(probes, disabled_providers, locked_provider, kind);
        let allowed = locked_provider.is_none() || locked_provider == Some(kind);
        (drawn && allowed).then_some(ModelPickerTab::Provider(kind))
    }));
    tabs
}

/// The picker's whole body when nothing can back a session: no agent CLI
/// found on this machine, and none left switched on.
///
/// A rail holding a lone star above an empty filter field would invite the
/// user to search a list that cannot have rows, so the panel names what is
/// missing and offers the page that fixes it. Its one button also carries the
/// panel's focus, which is what `escape` dispatches up from.
fn model_picker_empty_state(
    theme: &Theme,
    focus: &FocusHandle,
    popover: ContextMenuHandle,
    raku: WeakEntity<Raku>,
) -> AnyElement {
    let click_popover = popover.clone();
    let click_raku = raku.clone();
    div()
        .w(px(320.0))
        .rounded(px(13.0))
        .overflow_hidden()
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.raised)
        .shadow_lg()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(9.0))
        .px(px(24.0))
        .py(px(22.0))
        .child(
            div()
                .w(px(40.0))
                .h(px(40.0))
                .rounded(px(10.0))
                .bg(theme.overlay)
                .flex()
                .items_center()
                .justify_center()
                .child(icon("icons/bot.svg", 19.0, theme.text_tertiary)),
        )
        .child(
            div()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(tr!("models.no_providers_title")),
        )
        .child(
            div()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(sp(17.0))
                .text_center()
                .text_color(theme.text_secondary)
                .child(tr!("models.no_providers_description")),
        )
        .child(
            div()
                .id("model-picker-open-providers")
                .track_focus(focus)
                .tab_index(0)
                .tab_stop(true)
                .focus_visible(|style| style.border_color(theme.accent))
                .mt(px(3.0))
                .h(px(28.0))
                .px(px(11.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(theme.border_strong)
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_secondary)
                .hover(|element| element.bg(theme.overlay))
                .child(icon("icons/settings.svg", 11.0, theme.text_tertiary))
                .child(tr!("models.open_provider_settings"))
                .on_click(move |_, window, cx| {
                    open_provider_settings_from_picker(&click_raku, &click_popover, window, cx);
                })
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        open_provider_settings_from_picker(&raku, &popover, window, cx);
                        cx.stop_propagation();
                    }
                }),
        )
        .into_any_element()
}

/// Dismiss the picker and land on the Providers page, for both the empty
/// state's click and its keyboard activation. Closing first matters: the
/// picker returns focus to the composer as it closes, which would otherwise
/// pull focus straight back out of the settings view.
fn open_provider_settings_from_picker(
    raku: &WeakEntity<Raku>,
    popover: &ContextMenuHandle,
    window: &mut Window,
    cx: &mut App,
) {
    popover.close(window, cx);
    let _ = raku.update(cx, |this, cx| {
        this.open_settings_action(&OpenSettings, window, cx);
        this.open_settings_page(SettingsPage::Providers, cx);
    });
}

/// Whether the rail draws a tab for the provider at all, usable or not.
///
/// Installed on this machine and not switched off in the Providers settings.
/// Both of those are settings-level facts the user has already decided, so the
/// tab is absent rather than dimmed — the rail offers what could be picked,
/// not a catalog of everything Raku can speak to. A session locked to a
/// provider switched off afterwards keeps its own tab, since the picker is
/// that session's only route to another model.
pub(super) fn picker_rail_shows_provider(
    probes: &[ProviderProbe],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
    kind: ProviderKind,
) -> bool {
    let installed = probes
        .iter()
        .any(|probe| probe.provider == kind && probe.installed);
    let switched_off = disabled_providers.contains(&kind) && locked_provider != Some(kind);
    installed && !switched_off
}

pub(super) fn model_picker_subtitle(provider: ProviderKind, sub_provider: Option<&str>) -> String {
    let provider_name = provider.short_name();
    match sub_provider.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) if name.eq_ignore_ascii_case(provider_name) => provider_name.to_owned(),
        Some(name) => format!("{name} · {provider_name}"),
        None => provider_name.to_owned(),
    }
}

/// Whether the picker has nothing left to offer, so the composer's trigger
/// and the panel behind it both swap to their empty state.
///
/// `detection_settled` gates the whole answer. Every probe is seeded as "not
/// installed" and detection answers off the UI thread, so a pass that has
/// never completed means "not known yet", never "nothing here" — otherwise
/// the trigger would flash an empty state during every launch.
pub(super) fn picker_has_no_providers(
    probes: &[ProviderProbe],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
    detection_settled: bool,
) -> bool {
    detection_settled
        && !ProviderKind::ALL.into_iter().any(|kind| {
            picker_rail_shows_provider(probes, disabled_providers, locked_provider, kind)
        })
}

/// The models the picker lists, in display order.
///
/// Shared by the panel body and by `enter`'s handler so a keyboard cursor index
/// always means the same row in both.
pub(super) fn visible_picker_models(
    probes: &[ProviderProbe],
    favorites: &[FavoriteModel],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
    selected_tab: ModelPickerTab,
    normalized_query: &str,
) -> Vec<(ProviderKind, ProviderModel)> {
    let searching = !normalized_query.is_empty();
    let mut models = probes
        .iter()
        .filter(|probe| probe.installed)
        .flat_map(|probe| {
            probe
                .models
                .iter()
                .cloned()
                .map(move |model| (probe.provider, model))
        })
        .filter(|(kind, _)| locked_provider.is_none() || locked_provider == Some(*kind))
        // Switched-off providers keep serving the session already locked to
        // them, but offer nothing to new work — including favorites.
        .filter(|(kind, _)| !disabled_providers.contains(kind) || locked_provider == Some(*kind))
        .filter(|(kind, model)| {
            if searching {
                let searchable = format!(
                    "{} {} {} {}",
                    model.name,
                    model.id,
                    kind.short_name(),
                    model.sub_provider.as_deref().unwrap_or("")
                )
                .to_ascii_lowercase();
                return normalized_query
                    .split_whitespace()
                    .all(|token| searchable.contains(token));
            }
            match selected_tab {
                ModelPickerTab::Favorites => favorites
                    .iter()
                    .any(|favorite| favorite.provider == *kind && favorite.model == model.id),
                ModelPickerTab::Provider(provider) => provider == *kind,
            }
        })
        .collect::<Vec<_>>();
    if !searching && selected_tab == ModelPickerTab::Favorites {
        models.sort_by_key(|(kind, model)| {
            favorites
                .iter()
                .position(|favorite| favorite.provider == *kind && favorite.model == model.id)
                .unwrap_or(usize::MAX)
        });
    }
    models
}

/// One choice in an access menu: icon, label, a line saying what it allows,
/// and a check on the current one.
pub(super) fn access_option_row(
    theme: &Theme,
    icon_path: &'static str,
    label: String,
    description: String,
    selected: bool,
) -> AnyElement {
    div()
        .w(px(288.0))
        .py(px(4.0))
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(icon(icon_path, 14.0, theme.text_tertiary))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(theme.text)
                        .child(label),
                )
                .child(
                    div()
                        .w_full()
                        .mt(px(2.0))
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(14.0))
                        .whitespace_normal()
                        .text_color(theme.text_tertiary)
                        .child(description),
                ),
        )
        .when(selected, |element| {
            element.child(icon("icons/check.svg", 11.0, theme.text_tertiary))
        })
        .into_any_element()
}
