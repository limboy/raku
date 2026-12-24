//! The New Group Chat dialog: name the group, pick its members, and choose
//! how they answer. Each member runs on its agent's own provider. The same
//! form edits an existing group: switching a member off removes it, and
//! switching an agent on adds it, all applied on Save.

use gpui::{
    AnyElement, App, Entity, FocusHandle, FontWeight, KeyBinding, MouseButton, Subscription,
    Window, actions,
};

use super::super::*;
use super::{MemberRoundStatus, order_label};
use crate::model::{GroupMember, GroupReplyOrder, SubagentDefinition};
use crate::ui::ActivationExt as _;
use crate::ui::menu::dropdown_menu_with_priority;
use raku_protocol::group::MAX_GROUP_MEMBERS;

actions!(raku_group_dialog, [ConfirmGroupDialog, DismissGroupDialog]);

const DIALOG_CONTEXT: &str = "GroupDialog";
const DIALOG_INPUT_CONTEXT: &str = "GroupDialog > TextInput";
/// Same layer as the other modal dialogs.
const GROUP_DIALOG_PRIORITY: usize = 4;
/// The dialog's dropdowns paint above the dialog itself.
const GROUP_DIALOG_MENU_PRIORITY: usize = GROUP_DIALOG_PRIORITY + 1;

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            "secondary-enter",
            ConfirmGroupDialog,
            Some(DIALOG_INPUT_CONTEXT),
        ),
        KeyBinding::new("secondary-enter", ConfirmGroupDialog, Some(DIALOG_CONTEXT)),
        KeyBinding::new("escape", DismissGroupDialog, Some(DIALOG_CONTEXT)),
    ]);
}

/// One agent the dialog offers as a member.
struct MemberOption {
    agent: SubagentDefinition,
    selected: bool,
    /// The provider the member runs on, starting from the agent's own.
    provider: ProviderKind,
    /// When editing, the group member this option already is: a current one,
    /// or one removed earlier that switching on brings back.
    member: Option<Uuid>,
    /// The member left the group earlier.
    removed: bool,
}

impl MemberOption {
    fn new(agent: SubagentDefinition, provider: ProviderKind) -> Self {
        Self {
            agent,
            selected: false,
            provider,
            member: None,
            removed: false,
        }
    }

    /// A current member keeps running where it already runs, so only an
    /// option that would launch someone new needs its provider checked.
    fn launches_new(&self) -> bool {
        self.member.is_none() || self.removed
    }
}

pub(in crate::app) struct GroupDialogState {
    project_id: Uuid,
    /// The group being edited; `None` while creating one.
    editing: Option<Uuid>,
    name: Entity<TextInput>,
    options: Vec<MemberOption>,
    reply_order: GroupReplyOrder,
    /// The option the user chose to answer unaddressed messages.
    default_member: Option<usize>,
    /// Everyone answers unaddressed messages instead of one member.
    reply_all: bool,
    /// Held by the card itself, so a press on its body leaves a field
    /// without sending focus out of the dialog.
    card_focus: FocusHandle,
    create_focus: FocusHandle,
    cancel_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl GroupDialogState {
    pub(super) fn is_editing(&self, group_id: Uuid) -> bool {
        self.editing == Some(group_id)
    }

    pub(in crate::app) fn look_up_at(
        &self,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        crate::app::components::look_up_text_inputs_at(&[&self.name], position, cx)
    }

    pub(in crate::app) fn look_up_selection(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        crate::app::components::look_up_text_inputs_selection(&[&self.name], window, cx)
    }

    fn selected_count(&self) -> usize {
        self.options.iter().filter(|option| option.selected).count()
    }

    /// The option that answers unaddressed messages: the chosen one while
    /// it is still selected, else the first selected; `None` when everyone
    /// answers or no one is selected.
    fn effective_default(&self) -> Option<usize> {
        if self.reply_all {
            return None;
        }
        self.default_member
            .filter(|index| {
                self.options
                    .get(*index)
                    .is_some_and(|option| option.selected)
            })
            .or_else(|| self.options.iter().position(|option| option.selected))
    }
}

/// Providers that can run a member: installed, enabled, and able to launch
/// as a read-only child session.
pub(super) fn member_capable(provider: ProviderKind) -> bool {
    let capabilities = provider.capabilities();
    capabilities.side_chat && capabilities.subagent_target
}

impl Raku {
    pub(in crate::app) fn new_group_chat_action(
        &mut self,
        _: &NewGroupChat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_group_dialog(window, cx);
    }

    /// The provider an agent that names none runs on: the one new tasks
    /// start on when it can run a member, else the first that can.
    fn group_member_fallback_provider(&self, project_id: Uuid) -> ProviderKind {
        let default_provider = self.state.new_session(project_id).provider;
        if member_capable(default_provider) {
            return default_provider;
        }
        ProviderKind::ALL
            .into_iter()
            .find(|provider| member_capable(*provider) && self.provider_is_available(*provider))
            .unwrap_or(ProviderKind::Pi)
    }

    pub(in crate::app) fn open_group_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project_id) = self
            .selected_project()
            .map(|project| project.id)
            .or_else(|| self.state.projects.first().map(|project| project.id))
        else {
            self.show_toast(tr!("group.needs_project"));
            cx.notify();
            return;
        };
        let fallback = self.group_member_fallback_provider(project_id);
        let options = self
            .state
            .subagents
            .iter()
            .filter(|agent| agent.enabled)
            .map(|agent| MemberOption::new(agent.clone(), agent.provider.unwrap_or(fallback)))
            .collect();
        self.install_group_dialog(
            project_id,
            None,
            String::new(),
            options,
            GroupReplyOrder::Parallel,
            None,
            true,
            window,
            cx,
        );
    }

    /// Opens the form on an existing group: its name, its members in reply
    /// order, members who left earlier, then the other enabled agents.
    pub(in crate::app) fn open_group_edit_dialog(
        &mut self,
        group_id: Uuid,
        window: &mut Window,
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
        let Some(spec) = group.group_chat.as_ref() else {
            return;
        };
        let project_id = group.project_id;
        let title = group.title.clone();
        let fallback = self.group_member_fallback_provider(project_id);
        let option_for = |member: &GroupMember| MemberOption {
            selected: !member.removed,
            provider: member.agent.provider.unwrap_or(fallback),
            member: Some(member.session_id),
            removed: member.removed,
            agent: member.agent.clone(),
        };
        // Members keep the agent copy they were added with, so one whose
        // agent was since disabled or deleted is still listed to remove.
        let mut options: Vec<MemberOption> = spec.active_members().map(option_for).collect();
        let listed = |options: &[MemberOption], name: &str| {
            options.iter().any(|option| option.agent.name == name)
        };
        for member in spec.members.iter().filter(|member| member.removed) {
            if !listed(&options, member.name()) {
                options.push(option_for(member));
            }
        }
        for agent in self.state.subagents.iter().filter(|agent| agent.enabled) {
            if !listed(&options, &agent.name) {
                options.push(MemberOption::new(
                    agent.clone(),
                    agent.provider.unwrap_or(fallback),
                ));
            }
        }
        let reply_all = spec.default_reply == crate::model::GroupDefaultReply::All;
        let default_member = spec
            .default_member()
            .and_then(|id| options.iter().position(|option| option.member == Some(id)));
        let reply_order = spec.reply_order;
        self.install_group_dialog(
            project_id,
            Some(group_id),
            title,
            options,
            reply_order,
            default_member,
            reply_all,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn install_group_dialog(
        &mut self,
        project_id: Uuid,
        editing: Option<Uuid>,
        title: String,
        options: Vec<MemberOption>,
        reply_order: GroupReplyOrder,
        default_member: Option<usize>,
        reply_all: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = cx.new(|cx| {
            let mut input = TextInput::new(window, cx).placeholder(tr!("group.name_placeholder"));
            if !title.is_empty() {
                input.set_content(title, cx);
            }
            input
        });
        let name_focus = name.read(cx).focus_handle(cx);
        let subscriptions =
            vec![
                cx.subscribe_in(&name, window, |raku, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Submit(_)) {
                        raku.confirm_group_dialog(window, cx);
                    }
                }),
            ];
        self.dismiss_overlays_for_dialog(window, cx);
        self.group_chat.dialog = Some(GroupDialogState {
            project_id,
            editing,
            name,
            options,
            reply_order,
            default_member,
            reply_all,
            card_focus: cx.focus_handle(),
            create_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        });
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| window.focus(&name_focus, cx));
        });
        cx.notify();
    }

    pub(in crate::app) fn close_group_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.group_chat.dialog.take().is_none() {
            return;
        }
        let focus = self.composer_focus(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn update_group_dialog(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut GroupDialogState),
    ) {
        if let Some(dialog) = self.group_chat.dialog.as_mut() {
            update(dialog);
            cx.notify();
        }
    }

    /// Whether the dialog's choices can make a group: at least one member,
    /// each on a provider that can run it.
    fn group_dialog_can_create(&self) -> bool {
        let Some(dialog) = self.group_chat.dialog.as_ref() else {
            return false;
        };
        let selected: Vec<&MemberOption> = dialog
            .options
            .iter()
            .filter(|option| option.selected)
            .collect();
        !selected.is_empty()
            && selected.len() <= MAX_GROUP_MEMBERS
            && selected.iter().all(|option| {
                !option.launches_new()
                    || (member_capable(option.provider)
                        && self.provider_is_available(option.provider))
            })
    }

    fn confirm_group_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.group_dialog_can_create() {
            return;
        }
        let Some(dialog) = self.group_chat.dialog.take() else {
            return;
        };
        let name = dialog.name.read(cx).content().to_string();
        // Members keep their option order, so the default's index among the
        // selected options is its index in the group.
        let default_member = dialog.effective_default().map(|default| {
            dialog.options[..default]
                .iter()
                .filter(|option| option.selected)
                .count()
        });
        let resolve = |option: MemberOption| {
            let mut agent = option.agent;
            // The agent's own model and effort hold only on its own
            // provider; elsewhere the provider's default applies.
            if agent.provider != Some(option.provider) {
                agent.model = None;
                agent.reasoning_effort = None;
            }
            agent.provider = Some(option.provider);
            agent
        };
        let selected = dialog.options.into_iter().filter(|option| option.selected);
        if let Some(group_id) = dialog.editing {
            let members = selected
                .map(|option| match option.member {
                    Some(id) => super::EditedMember::Existing(id),
                    None => super::EditedMember::New(resolve(option)),
                })
                .collect();
            self.apply_group_edit(
                super::GroupEdit {
                    group_id,
                    name,
                    members,
                    reply_order: dialog.reply_order,
                    default_member,
                },
                cx,
            );
            let focus = self.composer_focus(cx);
            window.focus(&focus, cx);
            cx.notify();
            return;
        }
        let agents = selected.map(resolve).collect();
        if self
            .create_group_chat(
                super::NewGroup {
                    project_id: dialog.project_id,
                    name,
                    agents,
                    reply_order: dialog.reply_order,
                    default_member,
                },
                window,
                cx,
            )
            .is_none()
        {
            self.show_toast(tr!("group.create_failed"));
        }
        cx.notify();
    }

    /// "Model · Effort" for an agent on `provider`: its own model, or the
    /// provider's default when it names none. Reads only the cached probe.
    fn member_model_label(&self, agent: &SubagentDefinition, provider: ProviderKind) -> String {
        let probe = self.provider_probe(provider);
        let model = agent.model.as_deref().or_else(|| {
            probe
                .and_then(ProviderProbe::preferred_model)
                .map(|model| model.id.as_str())
        });
        let name = self.model_display_name(provider, model);
        let effort = agent.reasoning_effort.as_deref().map(|effort| {
            probe
                .and_then(|probe| probe.model(model?))
                .and_then(|model| {
                    model
                        .reasoning_efforts
                        .iter()
                        .find(|option| option.id == effort)
                })
                .map(|option| option.label.clone())
                .unwrap_or_else(|| effort.to_owned())
        });
        match effort {
            Some(effort) => format!("{name} · {effort}"),
            None => name,
        }
    }

    pub(in crate::app) fn render_group_dialog(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.group_chat.dialog.as_ref()?;
        let theme = Theme::current(cx);
        let weak = cx.entity().downgrade();
        let can_create = self.group_dialog_can_create();
        let full = dialog.selected_count() >= MAX_GROUP_MEMBERS;
        let reply_order = dialog.reply_order;
        let reply_all = dialog.reply_all;
        let default_member = dialog.effective_default();

        // One row per enabled agent: a switch to include it, its name and
        // description, and the provider it runs on.
        let mut members = div()
            .mx(px(16.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col();
        if dialog.options.is_empty() {
            members = members.child(
                div()
                    .px(px(12.0))
                    .py(px(12.0))
                    .text_size(sp(13.0))
                    .text_color(theme.text_tertiary)
                    .child(tr!("group.no_agents")),
            );
        }
        for (index, option) in dialog.options.iter().enumerate() {
            if index > 0 {
                members = members.child(div().mx(px(12.0)).h(px(1.0)).bg(theme.border));
            }
            let available = !option.launches_new()
                || (member_capable(option.provider) && self.provider_is_available(option.provider));
            let selected = option.selected;
            let live_status = dialog
                .editing
                .zip(option.member)
                .filter(|_| !option.removed)
                .and_then(|(group, member)| self.member_round_status(group, member));
            // While switched on, show live round status; once switched off,
            // spell out what Save will do to that member's turn.
            let round_note = live_status
                .filter(|_| !selected)
                .map(|status| match status {
                    MemberRoundStatus::Waiting => tr!("group.member_will_skip"),
                    MemberRoundStatus::Replying | MemberRoundStatus::NeedsApproval => {
                        tr!("group.member_will_stop")
                    }
                });
            let active_status = live_status.filter(|_| selected);
            let rejoins = option.removed;
            let toggle = toggle_switch(
                SharedString::from(format!("group-member-toggle-{index}")),
                selected,
                !selected && full,
                theme,
                cx,
                move |raku, _, cx| {
                    raku.update_group_dialog(cx, |dialog| {
                        if let Some(option) = dialog.options.get_mut(index) {
                            option.selected = !option.selected;
                        }
                    });
                },
            );
            let provider = option.provider;
            // What the member runs, read-only: the agent's own settings
            // change it.
            let model_label = self.member_model_label(&option.agent, provider);
            let description = option.agent.description.trim().to_owned();
            members = members.child(
                div()
                    .min_h(px(48.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(toggle)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .text_size(sp(13.0))
                            .line_height(sp(16.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(theme.text)
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(SharedString::from(option.agent.name.clone())),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            .text_size(sp(11.5))
                                            .text_color(theme.text_tertiary)
                                            .child(crate::ui::provider_mark(
                                                provider,
                                                11.0,
                                                crate::ui::provider_color(&theme, provider),
                                            ))
                                            .child(div().min_w_0().truncate().child(model_label)),
                                    ),
                            )
                            .when(!description.is_empty(), |column| {
                                column.child(
                                    div()
                                        .truncate()
                                        .text_size(sp(11.5))
                                        .text_color(theme.text_tertiary)
                                        .child(SharedString::from(description)),
                                )
                            })
                            .when(rejoins, |column| {
                                column.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .text_size(sp(11.5))
                                        .text_color(theme.text_tertiary)
                                        .child(icon(
                                            "icons/ant/history.svg",
                                            11.0,
                                            theme.text_tertiary,
                                        ))
                                        .child(tr!("group.member_rejoins")),
                                )
                            })
                            .when_some(round_note, |column, note| {
                                column.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .text_size(sp(11.5))
                                        .text_color(theme.warning)
                                        .child(icon("icons/alert-bold.svg", 11.0, theme.warning))
                                        .child(note),
                                )
                            })
                            .when(selected && !available, |column| {
                                column.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .text_size(sp(11.5))
                                        .text_color(theme.danger)
                                        .child(icon("icons/alert-bold.svg", 11.0, theme.danger))
                                        .child(tr!(
                                            "group.provider_unavailable",
                                            provider = provider.short_name()
                                        )),
                                )
                            }),
                    )
                    .when_some(active_status, |row, status| {
                        row.child(super::render_member_round_status(status, cx))
                    }),
            );
        }

        let order_handle = self.menu_handle("group-reply-order-menu", cx);
        let order_weak = weak.clone();
        let order_field = dropdown_menu_with_priority(
            MenuChip::new("group-reply-order")
                .label(order_label(reply_order))
                .selected(order_handle.is_open())
                .caret(true),
            "group-reply-order-dropdown",
            &order_handle,
            MenuAlign::BelowRight,
            GROUP_DIALOG_MENU_PRIORITY,
            move |_| {
                [GroupReplyOrder::Parallel, GroupReplyOrder::InTurn]
                    .into_iter()
                    .map(|order| {
                        let weak = order_weak.clone();
                        MenuItem::new(order_label(order), move |_, cx| {
                            let _ = weak.update(cx, |raku, cx| {
                                raku.update_group_dialog(cx, |dialog| dialog.reply_order = order);
                            });
                        })
                        .selected(order == reply_order)
                    })
                    .collect()
            },
        );
        // Who answers a message that @-mentions no one: everyone, or one
        // selected member.
        let default_handle = self.menu_handle("group-default-reply-menu", cx);
        let default_weak = weak.clone();
        let candidates: Vec<(usize, String)> = dialog
            .options
            .iter()
            .enumerate()
            .filter(|(_, option)| option.selected)
            .map(|(index, option)| (index, option.agent.name.clone()))
            .collect();
        let default_label = if reply_all {
            tr!("group.default_everyone")
        } else {
            default_member
                .and_then(|index| dialog.options.get(index))
                .map(|option| tr!("group.default_member", name = option.agent.name.clone()))
                .unwrap_or_else(|| tr!("group.default_none"))
        };
        let default_field = dropdown_menu_with_priority(
            MenuChip::new("group-default-reply")
                .label(default_label)
                .selected(default_handle.is_open())
                .caret(true),
            "group-default-reply-dropdown",
            &default_handle,
            MenuAlign::BelowRight,
            GROUP_DIALOG_MENU_PRIORITY,
            move |_| {
                let weak = default_weak.clone();
                let mut items = vec![
                    MenuItem::new(tr!("group.default_everyone"), move |_, cx| {
                        let _ = weak.update(cx, |raku, cx| {
                            raku.update_group_dialog(cx, |dialog| dialog.reply_all = true);
                        });
                    })
                    .selected(reply_all),
                ];
                if !candidates.is_empty() {
                    items.push(MenuItem::Separator);
                }
                items.extend(candidates.iter().map(|(index, name)| {
                    let weak = default_weak.clone();
                    let index = *index;
                    MenuItem::new(name.clone(), move |_, cx| {
                        let _ = weak.update(cx, |raku, cx| {
                            raku.update_group_dialog(cx, |dialog| {
                                dialog.default_member = Some(index);
                                dialog.reply_all = false;
                            });
                        });
                    })
                    .selected(!reply_all && default_member == Some(index))
                }));
                items
            },
        );
        let row = |label: String, control: AnyElement| {
            div()
                .min_h(px(40.0))
                .px(px(12.0))
                .py(px(6.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_none()
                        .text_size(sp(13.0))
                        .text_color(theme.text_secondary)
                        .child(label),
                )
                .child(div().min_w_0().flex().justify_end().child(control))
        };
        let settings = div()
            .mx(px(16.0))
            .mt(px(12.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .child(row(
                tr!("group.order_label"),
                order_field.into_any_element(),
            ))
            .child(div().mx(px(12.0)).h(px(1.0)).bg(theme.border))
            .child(row(
                tr!("group.default_label"),
                default_field.into_any_element(),
            ));

        let button = |id: &'static str, focus: &FocusHandle, primary: bool, enabled: bool| {
            div()
                .id(id)
                .track_focus(focus)
                .when(enabled, |button| button.tab_index(0))
                .h(px(28.0))
                .px(px(12.0))
                .rounded(px(7.0))
                .border_1()
                .flex()
                .items_center()
                .gap(px(8.0))
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .focus_visible(|style| style.border_color(theme.accent))
                .when(primary, |button| {
                    button
                        .border_color(theme.inverse)
                        .bg(theme.inverse)
                        .text_color(theme.on_inverse)
                })
                .when(!primary, |button| {
                    button
                        .border_color(theme.border_strong)
                        .text_color(theme.text)
                })
                .when(!enabled, |button| button.opacity(0.45))
                .when(enabled, |button| {
                    button
                        .hover(|style| style.opacity(0.9))
                        .active(|style| style.opacity(0.8))
                })
        };
        let cancel = button("group-dialog-cancel", &dialog.cancel_focus, false, true)
            .child(tr!("group.cancel"))
            .on_activation(cx, |raku, window, cx| raku.close_group_dialog(window, cx));
        let editing = dialog.editing.is_some();
        let create = button(
            "group-dialog-create",
            &dialog.create_focus,
            true,
            can_create,
        )
        .child(if editing {
            tr!("group.save")
        } else {
            tr!("group.create")
        })
        .child(div().text_size(sp(11.0)).opacity(0.6).child("⌘↩"))
        .when(can_create, |button| {
            button.on_activation(cx, |raku, window, cx| raku.confirm_group_dialog(window, cx))
        });

        let card = div()
            .id("group-dialog-card")
            .key_context(DIALOG_CONTEXT)
            .track_focus(&dialog.card_focus)
            .on_action(cx.listener(|raku, _: &ConfirmGroupDialog, window, cx| {
                raku.confirm_group_dialog(window, cx);
            }))
            .on_action(cx.listener(|raku, _: &DismissGroupDialog, window, cx| {
                raku.close_group_dialog(window, cx);
            }))
            .tab_group()
            .tab_stop(false)
            .w_full()
            .max_w(px(468.0))
            .max_h(px(640.0))
            .overflow_hidden()
            .rounded(px(18.0))
            .bg(theme.composer)
            .shadow_xl()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, {
                // A press on the card's body ends a field's edit; park focus on
                // the card so its keys (Escape, the confirm chord) still land.
                let card_focus = dialog.card_focus.clone();
                move |_, window, cx| {
                    if !window.default_prevented() {
                        window.focus(&card_focus, cx);
                    }
                    cx.stop_propagation();
                }
            })
            .child(
                div()
                    .h(px(48.0))
                    .px(px(16.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .text_size(sp(14.0))
                    .text_color(theme.text)
                    .child(icon(
                        if editing {
                            "icons/pencil.svg"
                        } else {
                            "icons/ant/users.svg"
                        },
                        15.0,
                        theme.text,
                    ))
                    .child(div().font_weight(FontWeight::MEDIUM).child(if editing {
                        tr!("group.edit_title")
                    } else {
                        tr!("group.title")
                    })),
            )
            .child(
                div()
                    .px(px(16.0))
                    .pb(px(6.0))
                    .text_size(sp(12.0))
                    .text_color(theme.text_tertiary)
                    .child(tr!("group.name_label")),
            )
            .child(
                // A single-line field takes no padding of its own; the box
                // insets it so the text clears the rounded border.
                div()
                    .mx(px(16.0))
                    .h(px(34.0))
                    .px(px(11.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.field)
                    .flex()
                    .items_center()
                    .text_size(sp(13.0))
                    .line_height(sp(16.0))
                    .text_color(theme.text)
                    .child(dialog.name.clone()),
            )
            .child(
                div()
                    .px(px(16.0))
                    .pt(px(14.0))
                    .pb(px(6.0))
                    .flex()
                    .justify_between()
                    .text_size(sp(12.0))
                    .text_color(theme.text_tertiary)
                    .child(tr!("group.members_label"))
                    .child(tr!("group.members_count", count = dialog.selected_count())),
            )
            .child(
                div()
                    .id("group-dialog-members")
                    .flex_shrink(1.0)
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(members),
            )
            .child(settings)
            .child(div().mt(px(14.0)).h(px(1.0)).bg(theme.border))
            .child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(cancel)
                    .child(create),
            );

        let scrim = if theme.is_dark {
            gpui::hsla(0.0, 0.0, 0.0, 0.34)
        } else {
            gpui::hsla(0.0, 0.0, 0.0, 0.16)
        };
        let layer = div()
            .id("group-dialog-layer")
            .absolute()
            .inset_0()
            .occlude()
            .bg(scrim)
            .p(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|raku, _, window, cx| raku.close_group_dialog(window, cx)),
            )
            .child(card);
        Some(
            gpui::deferred(layer)
                .with_priority(GROUP_DIALOG_PRIORITY)
                .into_any_element(),
        )
    }
}
