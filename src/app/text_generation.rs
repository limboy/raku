//! The "text generation" model: a provider and model the user picks to write
//! session titles and subagent descriptions, and the default writer of
//! generated commit messages.
//!
//! Generation is off until a provider is chosen, and every request follows an
//! explicit user action. Nothing here runs on its own while an agent works.

use super::side_chat::{resolve_provider_target, resolve_side_chat_reasoning_effort};
use super::*;

const TITLE_RECENT_MESSAGES: usize = 6;
const TITLE_MESSAGE_CHARS: usize = 1_200;

fn title_conversation(messages: &[Message]) -> String {
    let messages = messages.iter().filter(|message| {
        matches!(message.role, MessageRole::User | MessageRole::Assistant)
            && message.error.is_none()
            && !message.visible_content().trim().is_empty()
    });
    let first_request = messages
        .clone()
        .find(|message| message.role == MessageRole::User);
    let recent = messages
        .rev()
        .filter(|message| first_request.is_none_or(|request| message.id != request.id))
        .take(TITLE_RECENT_MESSAGES)
        .collect::<Vec<_>>();
    let mut conversation = String::new();
    for message in first_request.into_iter().chain(recent.into_iter().rev()) {
        let role = if message.role == MessageRole::User {
            "User"
        } else {
            "Assistant"
        };
        conversation.push_str(role);
        conversation.push_str(": ");
        conversation.extend(
            message
                .visible_content()
                .trim()
                .chars()
                .take(TITLE_MESSAGE_CHARS),
        );
        conversation.push_str("\n\n");
    }
    conversation
}

impl Raku {
    /// The provider and model that write text, or `None` while generation
    /// is off or the chosen provider is unavailable.
    pub(super) fn text_generation_target(&self) -> Option<(ProviderKind, Option<String>)> {
        let provider = self.state.text_generation_provider?;
        if !provider.capabilities().text_generation {
            return None;
        }
        resolve_provider_target(
            &self.probes,
            &self.state.disabled_providers,
            provider,
            self.state.text_generation_model.as_deref(),
        )
    }

    pub(super) fn text_generation_invocation(&self) -> Option<crate::git_commit::AgentInvocation> {
        let (provider, model) = self.text_generation_target()?;
        let probe = self.provider_probe(provider)?;
        let reasoning_effort = model
            .as_deref()
            .and_then(|model| probe.model(model))
            .and_then(|model| {
                resolve_side_chat_reasoning_effort(
                    model,
                    self.state.text_generation_reasoning_effort.as_deref(),
                )
            })
            .map(str::to_owned);
        Some(crate::git_commit::AgentInvocation {
            provider,
            binary: probe.path.clone()?,
            model,
            reasoning_effort,
        })
    }

    pub(super) fn generate_session_title(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return;
        };
        let Some(invocation) = self.text_generation_invocation() else {
            self.show_toast(tr!("session.generate_title_setup"));
            cx.notify();
            return;
        };
        if !self.generating_session_titles.insert(session_id) {
            return;
        }
        let original_title = session.title.clone();
        let conversation = session
            .detail_loaded
            .then(|| title_conversation(&session.messages));
        let daemon = self.daemon.clone();
        self.show_info_toast(tr!("session.generating_title"));
        cx.notify();

        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let conversation = match conversation {
                        Some(conversation) => conversation,
                        None => raku_client::persistence::hydrate_session(&daemon, session_id)?
                            .map(|session| title_conversation(&session.messages))
                            .unwrap_or_default(),
                    };
                    if conversation.is_empty() {
                        return Ok(None);
                    }
                    let workspace = raku_client::WorkspaceClient::new(daemon.client());
                    match workspace.request(
                        raku_client::WorkspaceOperation::GenerateSessionTitle {
                            conversation,
                            invocation,
                        },
                    )? {
                        raku_client::WorkspaceResult::SessionTitle { title } => Ok(Some(title)),
                        _ => anyhow::bail!("the daemon returned an invalid title response"),
                    }
                })
                .await;
            let _ = raku.update(cx, |raku, cx| {
                raku.generating_session_titles.remove(&session_id);
                let Some(session) = raku
                    .state
                    .sessions
                    .iter_mut()
                    .find(|session| session.id == session_id)
                else {
                    return;
                };
                // A rename made while the model was running takes precedence.
                if session.title != original_title || raku.session_rename == Some(session_id) {
                    return;
                }
                match result {
                    Ok(Some(title)) => {
                        let changed = session.set_title(title);
                        raku.show_success_toast(tr!("session.title_generated"));
                        if changed {
                            raku.state.mark_session_dirty(session_id);
                            raku.save();
                        }
                    }
                    Ok(None) => raku.show_toast(tr!("session.generate_title_empty")),
                    Err(_) => raku.show_toast(tr!("errors.generate_session_title")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ── Settings ──────────────────────────────────────────────────────────

    pub(super) fn render_text_generation_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let provider = self.state.text_generation_provider;
        let resolved = self.text_generation_target();
        let providers = ProviderKind::ALL
            .into_iter()
            .filter(|provider| provider.capabilities().text_generation)
            .filter(|provider| !self.state.disabled_providers.contains(provider))
            .filter(|provider| {
                self.provider_probe(*provider)
                    .is_some_and(|probe| probe.path.is_some())
            })
            .collect::<Vec<_>>();

        let weak = cx.entity().downgrade();
        let provider_handle = self.settings_menu_handle("text-generation-provider-selector", cx);
        let provider_selector = settings::dropdown(
            MenuChip::new("text-generation-provider-selector").label(provider.map_or_else(
                || tr!("text_generation.off"),
                |provider| provider.display_name().to_owned(),
            )),
            "text-generation-provider-selector-menu",
            &provider_handle,
            move |_| {
                let off = {
                    let weak = weak.clone();
                    MenuItem::new(tr!("text_generation.off"), move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.set_text_generation_target(None, None, cx);
                        });
                    })
                    .selected(provider.is_none())
                };
                std::iter::once(off)
                    .chain(providers.iter().map(|option| {
                        let option = *option;
                        let weak = weak.clone();
                        MenuItem::new(option.display_name(), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_text_generation_target(Some(option), None, cx);
                            });
                        })
                        .selected(provider == Some(option))
                    }))
                    .collect()
            },
        );

        let model_selector = provider.map(|provider| {
            let selected_model = resolved
                .as_ref()
                .filter(|(resolved, _)| *resolved == provider)
                .and_then(|(_, model)| model.clone());
            let models = self
                .provider_probe(provider)
                .map(|probe| {
                    probe
                        .models
                        .iter()
                        .map(|model| {
                            let label = match &model.sub_provider {
                                Some(sub) => format!("{sub} · {}", model.name),
                                None => model.name.clone(),
                            };
                            (model.id.clone(), label)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let weak = cx.entity().downgrade();
            let handle = self.settings_menu_handle("text-generation-model-selector", cx);
            let label = self.model_display_name(provider, selected_model.as_deref());
            settings::dropdown(
                MenuChip::new("text-generation-model-selector")
                    .label(label)
                    .disabled(models.is_empty()),
                "text-generation-model-selector-menu",
                &handle,
                move |_| {
                    models
                        .iter()
                        .map(|(id, label)| {
                            let weak = weak.clone();
                            let model = id.clone();
                            MenuItem::new(label.clone(), move |_, cx| {
                                let model = model.clone();
                                let _ = weak.update(cx, |this, cx| {
                                    this.set_text_generation_target(
                                        Some(provider),
                                        Some(model),
                                        cx,
                                    );
                                });
                            })
                            .selected(selected_model.as_deref() == Some(id.as_str()))
                        })
                        .collect()
                },
            )
        });

        let effort_selector = resolved.as_ref().and_then(|(provider, model)| {
            let model = self.provider_probe(*provider)?.model(model.as_deref()?)?;
            let selected_effort = resolve_side_chat_reasoning_effort(
                model,
                self.state.text_generation_reasoning_effort.as_deref(),
            )?;
            let label = model
                .reasoning_efforts
                .iter()
                .find(|option| option.id == selected_effort)?
                .label
                .clone();
            let selected_effort = selected_effort.to_owned();
            let efforts = model.reasoning_efforts.clone();
            let weak = cx.entity().downgrade();
            let handle = self.settings_menu_handle("text-generation-effort-selector", cx);
            Some(settings::dropdown(
                MenuChip::new("text-generation-effort-selector").label(label),
                "text-generation-effort-selector-menu",
                &handle,
                move |_| {
                    efforts
                        .iter()
                        .map(|option| {
                            let weak = weak.clone();
                            let effort = option.id.clone();
                            MenuItem::new(option.label.clone(), move |_, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.set_text_generation_reasoning_effort(effort.clone(), cx);
                                });
                            })
                            .selected(option.id == selected_effort)
                        })
                        .collect()
                },
            ))
        });

        let row = |title: String, control: AnyElement| {
            div()
                .w_full()
                .min_h(px(60.0))
                .px(px(20.0))
                .py(px(12.0))
                .flex()
                .items_center()
                .gap(px(24.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(sp(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(title),
                )
                .child(control)
        };
        let divider = || div().mx(px(20.0)).h(px(1.0)).bg(theme.border);

        div()
            .mt(px(15.0))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .rounded(px(13.0))
                    .overflow_hidden()
                    .bg(theme.settings_card())
                    .child(row(
                        tr!("side_chat.provider"),
                        provider_selector.into_any_element(),
                    ))
                    .when_some(model_selector, |card, selector| {
                        card.child(divider())
                            .child(row(tr!("side_chat.model"), selector))
                    })
                    .when_some(effort_selector, |card, selector| {
                        card.child(divider())
                            .child(row(tr!("models.reasoning"), selector))
                    }),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(4.0))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(18.0))
                    .text_color(theme.text_secondary)
                    .whitespace_normal()
                    .child(tr!("text_generation.description")),
            )
            .child(
                div()
                    .mt(px(12.0))
                    .w_full()
                    .flex()
                    .flex_col()
                    .rounded(px(13.0))
                    .overflow_hidden()
                    .bg(theme.settings_card())
                    .child(row(
                        tr!("composer_predictions.settings_title"),
                        toggle_switch(
                            "composer-predictions-toggle",
                            self.state.composer_predictions_enabled,
                            false,
                            theme,
                            cx,
                            |this, _, cx| {
                                let next = !this.state.composer_predictions_enabled;
                                this.set_composer_predictions_enabled(next, cx);
                            },
                        )
                        .into_any_element(),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(4.0))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(18.0))
                    .text_color(theme.text_secondary)
                    .whitespace_normal()
                    .child(tr!("composer_predictions.description")),
            )
            .into_any_element()
    }

    fn set_text_generation_target(
        &mut self,
        provider: Option<ProviderKind>,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.state.text_generation_provider != provider
            || self.state.text_generation_model != model
        {
            self.state.text_generation_reasoning_effort = None;
        }
        self.state.text_generation_provider = provider;
        self.state.text_generation_model = model;
        self.save();
        cx.notify();
    }

    fn set_text_generation_reasoning_effort(&mut self, effort: String, cx: &mut Context<Self>) {
        self.state.text_generation_reasoning_effort = Some(effort);
        self.save();
        cx.notify();
    }
}
