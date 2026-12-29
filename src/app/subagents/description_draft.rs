//! Writing an agent's description in Settings → Subagents: the field, and the
//! button in it that has the text generation model write or improve the text
//! in place. One press undoes it.

use super::super::*;
use crate::model::{ProviderModel, SubagentDefinition, SubagentToolAgent};
use raku_client::workspace::AgentDescriptionRequest;

/// Labels of past work a draft reads; the newest say best what it is for now.
const MAX_PAST_TASKS: usize = 12;

/// What a generated description replaced.
struct Replaced {
    previous: String,
    /// The public model listing the new text drew on, if one matched.
    model: Option<String>,
}

/// State of the open editor's description, dropped when it loads an agent.
#[derive(Default)]
pub(super) struct DescriptionDraft {
    generating: bool,
    /// Bumped whenever a request in flight stops being wanted.
    generation: u64,
    /// Kept until the generated text is edited.
    replaced: Option<Replaced>,
    /// The agent moved to another model since its description was written.
    model_changed: bool,
}

impl DescriptionDraft {
    /// Forget everything, including a request still running.
    pub(super) fn reset(&mut self) {
        self.cancel();
        self.replaced = None;
        self.model_changed = false;
    }

    /// The agent runs on another model now, so text being written about the
    /// old one is void and a saved description may no longer fit.
    pub(super) fn model_changed(&mut self, described: bool) {
        self.reset();
        self.model_changed = described;
    }

    /// The user's own edit wins over a request made for the text before it.
    pub(super) fn description_edited(&mut self) {
        self.reset();
    }

    fn cancel(&mut self) {
        self.generating = false;
        self.generation += 1;
    }

    fn begin(&mut self) -> u64 {
        self.generating = true;
        self.generation += 1;
        self.generation
    }

    /// Whether the result of request `generation` is still wanted.
    fn finish(&mut self, generation: u64) -> bool {
        let wanted = self.generating && self.generation == generation;
        if wanted {
            self.generating = false;
        }
        wanted
    }
}

/// Labels of the work `agent` was given before, newest first, each once.
fn past_tasks(sessions: &[AgentSession], agent: &str) -> Vec<String> {
    let mut children = sessions
        .iter()
        .filter_map(|session| Some((session.created_at, session.subagent.as_ref()?)))
        .filter(|(_, origin)| origin.agent == agent && origin.description != agent)
        .collect::<Vec<_>>();
    children.sort_by_key(|(created_at, _)| std::cmp::Reverse(*created_at));
    let mut seen = HashSet::new();
    children
        .into_iter()
        .map(|(_, origin)| origin.description.as_str())
        .filter(|label| seen.insert(*label))
        .take(MAX_PAST_TASKS)
        .map(str::to_owned)
        .collect()
}

impl Raku {
    fn agent_description_request(&self, agent: &SubagentDefinition) -> AgentDescriptionRequest {
        // Without a model of its own an agent may take its task's, so there
        // is no one model to describe.
        let model = agent
            .provider
            .zip(agent.model.as_deref())
            .map(|(provider, id)| {
                self.provider_probe(provider)
                    .and_then(|probe| probe.model(id))
                    .cloned()
                    .unwrap_or_else(|| ProviderModel::new(id, id))
            });
        AgentDescriptionRequest {
            name: agent.name.clone(),
            description: agent.description.clone(),
            instructions: agent.instructions.clone(),
            read_only: agent.read_only,
            model,
            past_tasks: past_tasks(&self.state.sessions, &agent.name),
            peers: self
                .state
                .subagents
                .iter()
                .filter(|peer| peer.enabled && peer.name != agent.name)
                .map(|peer| SubagentToolAgent {
                    name: peer.name.clone(),
                    description: peer.description.clone(),
                })
                .collect(),
        }
    }

    /// Replace the open editor's description and save it. The field keeps its
    /// own undo history, so ⌘Z works on it as well.
    fn replace_description(&mut self, text: &str, cx: &mut Context<Self>) {
        self.subagents.settings.description.update(cx, |input, cx| {
            input.replace_range(0..input.content().len(), text, cx)
        });
        self.commit_subagent_settings(cx);
    }

    /// Write the open editor's description, or stop writing it.
    fn toggle_description_generation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_subagent_editor(cx);
        if self.subagents.settings.draft.generating {
            self.subagents.settings.draft.cancel();
            cx.notify();
            return;
        }
        let Some(agent) = self
            .subagents
            .settings
            .editing
            .and_then(|index| self.state.subagents.get(index))
        else {
            return;
        };
        let request = self.agent_description_request(agent);
        if request.description.is_empty() {
            // Whether it gets text or a request for a few words, the field
            // is where the user goes on.
            let focus = self.subagents.settings.description.read(cx).focus();
            window.focus(&focus, cx);
        }
        let Some(invocation) = self.text_generation_invocation() else {
            self.show_toast(tr!("session.generate_title_setup"));
            cx.notify();
            return;
        };
        let generation = self.subagents.settings.draft.begin();
        cx.notify();
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match workspace.request(
                        raku_client::WorkspaceOperation::GenerateAgentDescription {
                            request,
                            invocation,
                        },
                    ) {
                        Ok(raku_client::WorkspaceResult::AgentDescription {
                            description,
                            model,
                        }) => Ok((description, model)),
                        Ok(_) => Err(tr!("errors.generate_agent_description")),
                        Err(error) => Err(format!("{error:#}")),
                    }
                })
                .await;
            let _ = raku.update(cx, |raku, cx| {
                // Typing emits its edit after this update may already be
                // queued; read the field before trusting the request.
                raku.sync_subagent_editor(cx);
                let settings = &mut raku.subagents.settings;
                if !settings.draft.finish(generation) || settings.editing.is_none() {
                    return;
                }
                match result {
                    Ok((text, model)) => {
                        let previous = settings.description.read(cx).content().to_owned();
                        raku.replace_description(&text, cx);
                        raku.subagents.settings.draft.replaced = Some(Replaced { previous, model });
                    }
                    Err(error) => raku.show_toast(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn undo_description_generation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(replaced) = self.subagents.settings.draft.replaced.take() else {
            return;
        };
        self.replace_description(&replaced.previous, cx);
        // The button is gone; its result is where to go on from.
        let focus = self.subagents.settings.description.read(cx).focus();
        window.focus(&focus, cx);
        cx.notify();
    }

    /// The description field with its actions inside. They are icons named by
    /// their tooltips; the warning also says its text when pressed, because a
    /// tooltip needs a pointer.
    pub(super) fn render_description_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let settings = &self.subagents.settings;
        let draft = &settings.draft;

        let action = |id: &'static str,
                      path: &'static str,
                      spinning: bool,
                      label: String,
                      run: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            let mark = icon(path, 13.0, theme.text_secondary);
            div()
                .id(id)
                .size(px(22.0))
                .flex_none()
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_default()
                .tab_index(0)
                .focus_ring(theme)
                .hover(|element| element.bg(theme.overlay))
                .active(|element| element.bg(theme.overlay_strong))
                .tooltip(Tooltip::text(label))
                .child(if spinning {
                    motion::spin(mark)
                } else {
                    mark.into_any_element()
                })
                .on_click(cx.listener(move |this, _, window, cx| run(this, window, cx)))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        run(this, window, cx);
                        cx.stop_propagation();
                    }
                }))
        };

        let actions = div()
            .flex()
            .flex_none()
            .gap(px(2.0))
            .when(draft.model_changed, |row| {
                row.child(action(
                    "subagent-description-stale",
                    "icons/alert.svg",
                    false,
                    tr!("subagent.description_model_changed"),
                    |this, _, cx| {
                        this.show_info_toast(tr!("subagent.description_model_changed"));
                        cx.notify();
                    },
                ))
            })
            .when_some(draft.replaced.as_ref(), |row, replaced| {
                row.child(action(
                    "subagent-description-undo",
                    "icons/ant/undo.svg",
                    false,
                    match &replaced.model {
                        Some(model) => tr!("subagent.description_undo_source", model = model),
                        None => tr!("subagent.description_undo"),
                    },
                    Self::undo_description_generation,
                ))
            })
            .child(if draft.generating {
                action(
                    "subagent-description-generate",
                    "icons/loader-circle.svg",
                    true,
                    tr!("subagent.description_generating"),
                    Self::toggle_description_generation,
                )
            } else {
                action(
                    "subagent-description-generate",
                    "icons/sparkle.svg",
                    false,
                    tr!("subagent.description_generate"),
                    Self::toggle_description_generation,
                )
            });

        let field = TextField::new("subagent-description-field", settings.description.clone())
            .grows()
            .w_full()
            .max_w(px(360.0))
            .child(actions);

        // The other rows center their title; this one keeps it on the first
        // line as the field grows.
        div()
            .w_full()
            .py(px(8.0))
            .flex()
            .items_start()
            .gap(px(24.0))
            .child(
                div()
                    .w(px(110.0))
                    .h(px(28.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("subagent.description")),
            )
            .child(div().flex_1().min_w_0().flex().justify_end().child(field))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SubagentOrigin;

    #[test]
    fn a_result_nobody_waits_for_is_dropped() {
        let mut draft = DescriptionDraft::default();
        let stopped = draft.begin();
        draft.cancel();
        assert!(!draft.finish(stopped));

        let edited = draft.begin();
        draft.description_edited();
        assert!(!draft.generating, "typing stops the writing");
        assert!(!draft.finish(edited));

        let superseded = draft.begin();
        draft.model_changed(true);
        let current = draft.begin();
        assert!(!draft.finish(superseded));
        assert!(draft.finish(current));
        assert!(!draft.finish(current), "a result lands once");
    }

    #[test]
    fn undo_lasts_until_the_text_is_edited() {
        let mut draft = DescriptionDraft {
            replaced: Some(Replaced {
                previous: "rough words".into(),
                model: None,
            }),
            ..DescriptionDraft::default()
        };
        draft.begin();
        assert!(draft.replaced.is_some());
        draft.description_edited();
        assert!(draft.replaced.is_none());
    }

    #[test]
    fn a_model_change_questions_only_a_written_description() {
        let mut draft = DescriptionDraft::default();
        draft.model_changed(false);
        assert!(!draft.model_changed);
        draft.model_changed(true);
        assert!(draft.model_changed);
        draft.description_edited();
        assert!(!draft.model_changed);
    }

    #[test]
    fn past_tasks_are_the_agents_own_newest_first_and_unique() {
        let parent = Uuid::new_v4();
        let child = |agent: &str, description: &str, created_at: u64| {
            let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
            session.created_at = created_at;
            session.subagent = Some(SubagentOrigin {
                parent_session_id: parent,
                call_id: None,
                agent: agent.to_owned(),
                description: description.to_owned(),
                read_only: false,
                background: false,
                delivered: true,
                worked_seconds: None,
                resumed_calls: Vec::new(),
                scheduled_run: None,
            });
            session
        };
        let sessions = vec![
            child("scout", "Find callers", 1),
            child("scout", "List routes", 3),
            child("other", "Draw a cat", 4),
            child("scout", "Find callers", 5),
            // A call without a label takes the agent's name.
            child("scout", "scout", 6),
            AgentSession::new(Uuid::new_v4(), ProviderKind::Pi),
        ];
        assert_eq!(
            past_tasks(&sessions, "scout"),
            ["Find callers", "List routes"]
        );
        assert!(past_tasks(&sessions, "unused").is_empty());
    }
}
