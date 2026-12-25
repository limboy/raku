//! New/edit automation dialog and automation-only session header controls.

use gpui::{
    AnyElement, App, Entity, FocusHandle, KeyBinding, MouseButton, SharedString, Subscription,
    Window, actions,
};

use super::automations::{
    AutomationAccess, automation_access_mode_label, automation_delivery_label,
    automation_schedule_label, automation_time_label, automation_weekday_label,
    format_automation_timestamp,
};
use super::*;
use crate::model::{
    AUTOMATION_MAX_CONSECUTIVE_FAILURES, AUTOMATION_MIN_INTERVAL_MINUTES, AutomationAccessMode,
    AutomationDeliveryMode, AutomationSchedule, ProviderKind, SessionAutomation,
};
use crate::ui::menu::{dropdown_menu_with_priority, scrollable_dropdown_menu_with_priority};
use crate::ui::{ActivationExt as _, motion};

actions!(
    raku_automation_dialog,
    [ConfirmAutomationDialog, DismissAutomationDialog]
);

const DIALOG_CONTEXT: &str = "AutomationDialog";
const AUTOMATION_DIALOG_PRIORITY: usize = 4;
const AUTOMATION_DIALOG_MENU_PRIORITY: usize = AUTOMATION_DIALOG_PRIORITY + 1;
const DIALOG_INPUT_CONTEXT: &str = "AutomationDialog > TextInput";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            "secondary-enter",
            ConfirmAutomationDialog,
            Some(DIALOG_INPUT_CONTEXT),
        ),
        KeyBinding::new(
            "secondary-enter",
            ConfirmAutomationDialog,
            Some(DIALOG_CONTEXT),
        ),
        KeyBinding::new("escape", DismissAutomationDialog, Some(DIALOG_CONTEXT)),
    ]);
}

type AutomationMenuApply = Rc<dyn Fn(&mut Raku, &mut Context<Raku>)>;

const AUTOMATION_TIME_STEP_MINUTES: u16 = 15;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutomationDialogTarget {
    New,
    Edit(Uuid),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutomationFrequency {
    Interval,
    Daily,
    Weekly,
}

impl AutomationFrequency {
    const ALL: [Self; 3] = [Self::Interval, Self::Daily, Self::Weekly];

    fn label(self) -> String {
        match self {
            Self::Interval => tr!("automation.frequency_interval"),
            Self::Daily => tr!("automation.frequency_daily"),
            Self::Weekly => tr!("automation.frequency_weekly"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutomationIntervalUnit {
    Minutes,
    Hours,
}

impl AutomationIntervalUnit {
    const ALL: [Self; 2] = [Self::Minutes, Self::Hours];

    fn label(self) -> String {
        match self {
            Self::Minutes => tr!("automation.unit_minutes"),
            Self::Hours => tr!("automation.unit_hours"),
        }
    }
}

pub(super) struct AutomationDialogState {
    target: AutomationDialogTarget,
    prompt: Entity<TextInput>,
    frequency: AutomationFrequency,
    interval: Entity<TextInput>,
    interval_unit: AutomationIntervalUnit,
    weekday: u8,
    hour: u8,
    minute: u8,
    delivery: AutomationDeliveryMode,
    provider: ProviderKind,
    model: Option<String>,
    reasoning_effort: Option<String>,
    access: AutomationAccessMode,
    card_focus: FocusHandle,
    delivery_info_focus: FocusHandle,
    access_info_focus: FocusHandle,
    cancel_focus: FocusHandle,
    save_focus: FocusHandle,
    run_now_focus: FocusHandle,
    delete_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl AutomationDialogState {
    pub(super) fn editing_session(&self) -> Option<Uuid> {
        match self.target {
            AutomationDialogTarget::New => None,
            AutomationDialogTarget::Edit(session_id) => Some(session_id),
        }
    }

    pub(super) fn look_up_at(
        &self,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        crate::app::components::look_up_text_inputs_at(
            &[&self.prompt, &self.interval],
            position,
            cx,
        )
    }

    pub(super) fn look_up_selection(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        crate::app::components::look_up_text_inputs_selection(
            &[&self.prompt, &self.interval],
            window,
            cx,
        )
    }

    fn interval_minutes(&self, cx: &App) -> Option<u32> {
        let count: u32 = self.interval.read(cx).content().trim().parse().ok()?;
        let minutes = match self.interval_unit {
            AutomationIntervalUnit::Minutes => count,
            AutomationIntervalUnit::Hours => count.checked_mul(60)?,
        };
        (minutes >= AUTOMATION_MIN_INTERVAL_MINUTES).then_some(minutes)
    }

    fn schedule(&self, cx: &App) -> Option<AutomationSchedule> {
        Some(match self.frequency {
            AutomationFrequency::Interval => AutomationSchedule::EveryMinutes {
                minutes: self.interval_minutes(cx)?,
            },
            AutomationFrequency::Daily => AutomationSchedule::Daily {
                hour: self.hour,
                minute: self.minute,
            },
            AutomationFrequency::Weekly => AutomationSchedule::Weekly {
                weekday: self.weekday,
                hour: self.hour,
                minute: self.minute,
            },
        })
    }
}

fn default_model_and_effort(probe: Option<&ProviderProbe>) -> (Option<String>, Option<String>) {
    let model = probe.and_then(ProviderProbe::preferred_model);
    let model_id = model.map(|candidate| candidate.id.clone());
    let effort = model
        .and_then(|candidate| side_chat::resolve_side_chat_reasoning_effort(candidate, None))
        .map(str::to_owned);
    (model_id, effort)
}

impl Raku {
    fn automation_provider_available(&self, provider: ProviderKind) -> bool {
        !self.state.disabled_providers.contains(&provider)
            && self
                .provider_probe(provider)
                .is_some_and(|probe| probe.path.is_some())
    }

    fn default_automation_provider(&self) -> ProviderKind {
        if let Some(session) = self.selected_session()
            && self.automation_provider_available(session.provider)
        {
            return session.provider;
        }
        ProviderKind::ALL
            .into_iter()
            .find(|&provider| self.automation_provider_available(provider))
            .unwrap_or(ProviderKind::Claude)
    }

    pub(super) fn open_new_automation_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let provider = self.default_automation_provider();
        let (model, reasoning_effort) = default_model_and_effort(self.provider_probe(provider));
        self.open_automation_dialog_inner(
            AutomationDialogTarget::New,
            String::new(),
            AutomationSchedule::default(),
            AutomationDeliveryMode::Always,
            provider,
            model,
            reasoning_effort,
            AutomationAccessMode::ReadOnly,
            window,
            cx,
        );
    }

    pub(super) fn open_edit_automation_dialog(
        &mut self,
        session_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return;
        };
        let Some(automation) = session.automation.clone() else {
            return;
        };
        self.open_automation_dialog_inner(
            AutomationDialogTarget::Edit(session_id),
            automation.prompt,
            automation.schedule,
            automation.delivery,
            automation.provider,
            automation.model,
            automation.reasoning_effort,
            automation.access,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn open_automation_dialog_inner(
        &mut self,
        target: AutomationDialogTarget,
        initial_prompt: String,
        schedule: AutomationSchedule,
        delivery: AutomationDeliveryMode,
        provider: ProviderKind,
        model: Option<String>,
        reasoning_effort: Option<String>,
        access: AutomationAccessMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = cx.new(|cx| {
            let mut input = TextInput::new(window, cx)
                .multi_line()
                .auto_height_within(px(66.0), px(180.0))
                .placeholder(tr!("automation.prompt_placeholder"));
            input.set_padding_x(px(10.0));
            input
        });
        prompt.update(cx, |input, cx| {
            input.set_content(initial_prompt, cx);
        });
        let prompt_focus = prompt.read(cx).focus_handle(cx);

        let today = {
            use chrono::Datelike as _;
            chrono::Local::now().weekday().num_days_from_monday() as u8
        };
        let (mut frequency, mut interval_count, mut interval_unit) = (
            AutomationFrequency::Interval,
            1,
            AutomationIntervalUnit::Hours,
        );
        let (mut weekday, mut hour, mut minute) = (today, 9, 0);
        match schedule {
            AutomationSchedule::EveryMinutes { minutes } if minutes % 60 == 0 => {
                interval_count = minutes / 60;
            }
            AutomationSchedule::EveryMinutes { minutes } => {
                interval_count = minutes;
                interval_unit = AutomationIntervalUnit::Minutes;
            }
            AutomationSchedule::Daily {
                hour: saved_hour,
                minute: saved_minute,
            } => {
                frequency = AutomationFrequency::Daily;
                (hour, minute) = (saved_hour, saved_minute);
            }
            AutomationSchedule::Weekly {
                weekday: saved_weekday,
                hour: saved_hour,
                minute: saved_minute,
            } => {
                frequency = AutomationFrequency::Weekly;
                (weekday, hour, minute) = (saved_weekday.min(6), saved_hour, saved_minute);
            }
        }
        let interval = cx.new(|cx| TextInput::new(window, cx));
        interval.update(cx, |input, cx| {
            input.set_content(interval_count.to_string(), cx);
        });
        let subscriptions = vec![cx.subscribe_in(
            &interval,
            window,
            |raku, _, event: &InputEvent, window, cx| match event {
                InputEvent::Submit(_) => raku.confirm_automation_dialog(false, window, cx),
                InputEvent::Edited => cx.notify(),
                _ => {}
            },
        )];

        self.dismiss_overlays_for_dialog(window, cx);
        self.automation_dialog = Some(AutomationDialogState {
            target,
            prompt,
            frequency,
            interval,
            interval_unit,
            weekday,
            hour,
            minute,
            delivery,
            provider,
            model,
            reasoning_effort,
            access,
            card_focus: cx.focus_handle(),
            delivery_info_focus: cx.focus_handle(),
            access_info_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            save_focus: cx.focus_handle(),
            run_now_focus: cx.focus_handle(),
            delete_focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        });

        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| window.focus(&prompt_focus, cx));
        });
        cx.notify();
    }

    pub(super) fn close_automation_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.automation_dialog.take().is_none() {
            return;
        }
        if self.selected_session().is_some()
            && !self.viewing_empty_automations()
            && !self.viewing_empty_favorites()
        {
            let focus = self.composer_focus(cx);
            window.focus(&focus, cx);
        } else {
            window.focus(&self.transcript_focus, cx);
        }
        cx.notify();
    }

    fn update_automation_dialog(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut AutomationDialogState),
    ) {
        if let Some(dialog) = self.automation_dialog.as_mut() {
            update(dialog);
            cx.notify();
        }
    }

    fn set_automation_dialog_provider(&mut self, provider: ProviderKind, cx: &mut Context<Self>) {
        let (model, effort) = default_model_and_effort(self.provider_probe(provider));
        self.update_automation_dialog(cx, |dialog| {
            dialog.provider = provider;
            dialog.model = model;
            dialog.reasoning_effort = effort;
        });
    }

    fn set_automation_dialog_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        let provider = self
            .automation_dialog
            .as_ref()
            .map(|dialog| dialog.provider);
        let effort = provider
            .and_then(|provider| self.provider_probe(provider))
            .and_then(|probe| probe.model(&model_id))
            .and_then(|candidate| side_chat::resolve_side_chat_reasoning_effort(candidate, None))
            .map(str::to_owned);
        self.update_automation_dialog(cx, |dialog| {
            dialog.model = Some(model_id);
            dialog.reasoning_effort = effort;
        });
    }

    fn confirm_automation_dialog(
        &mut self,
        run_immediately: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = self.automation_dialog.as_ref() else {
            return;
        };
        let target = dialog.target;
        let Some(schedule) = dialog.schedule(cx) else {
            return;
        };
        let prompt = dialog.prompt.read(cx).content().trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let delivery = dialog.delivery;
        let provider = dialog.provider;
        let model = dialog.model.clone();
        let reasoning_effort = dialog.reasoning_effort.clone();
        let access = dialog.access;
        if !self.automation_provider_available(provider) {
            return;
        }

        self.close_automation_dialog(window, cx);
        match target {
            AutomationDialogTarget::New => {
                self.create_automation(
                    prompt,
                    schedule,
                    delivery,
                    provider,
                    model,
                    reasoning_effort,
                    access,
                    run_immediately,
                    cx,
                );
            }
            AutomationDialogTarget::Edit(session_id) => {
                self.update_automation(
                    session_id,
                    prompt,
                    schedule,
                    delivery,
                    provider,
                    model,
                    reasoning_effort,
                    access,
                    cx,
                );
                if run_immediately {
                    self.trigger_automation_now(session_id, cx);
                }
            }
        }
    }

    fn delete_from_automation_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(AutomationDialogTarget::Edit(session_id)) =
            self.automation_dialog.as_ref().map(|dialog| dialog.target)
        else {
            return;
        };
        self.close_automation_dialog(window, cx);
        self.request_session_removal(session_id, false, window, cx);
    }

    /// Header controls rendered only on standalone automation sessions.
    pub(super) fn render_automation_header_controls(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.selected_session()?;
        let automation = session.automation.as_ref()?;
        let session_id = session.id;
        let running = self.is_automation_running(session_id);
        let theme = Theme::current(cx);

        let run_focus =
            self.transcript_control_focus(format!("automation-header-run-{session_id}"), cx);
        let run_button = div()
            .id("header-automation-run")
            .role(gpui::Role::Button)
            .aria_label(tr!("automation.run_now"))
            .track_focus(&run_focus)
            .tab_index(0)
            .size(px(28.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .when(!running, |button| {
                button
                    .hover(|style| style.bg(theme.overlay))
                    .active(|style| style.bg(theme.overlay_strong))
            })
            .tooltip(Tooltip::text(if running {
                tr!("automation.header_running")
            } else {
                tr!("automation.run_now")
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_activation(cx, move |raku, _, cx| {
                if !running {
                    raku.trigger_automation_now(session_id, cx);
                }
            })
            .child(if running {
                motion::spin_slow(icon("icons/loader-circle-bold.svg", 15.0, theme.working()))
            } else {
                icon("icons/ant/play.svg", 18.0, theme.text).into_any_element()
            });

        let enabled = automation.enabled;
        let toggle_label = if enabled {
            tr!("automation.pause")
        } else {
            tr!("automation.resume")
        };
        let toggle_focus =
            self.transcript_control_focus(format!("automation-header-toggle-{session_id}"), cx);
        let toggle_button = div()
            .id("header-automation-toggle")
            .role(gpui::Role::Button)
            .aria_label(toggle_label.clone())
            .track_focus(&toggle_focus)
            .tab_index(0)
            .size(px(28.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .tooltip(Tooltip::text(toggle_label))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_activation(cx, move |raku, _, cx| {
                raku.set_automation_enabled(session_id, !enabled, cx);
            })
            .child(icon(
                if enabled {
                    "icons/ant/pause.svg"
                } else {
                    "icons/ant/play-circle.svg"
                },
                18.0,
                theme.text,
            ));

        Some(
            div()
                .tab_group()
                .tab_stop(false)
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(run_button)
                .child(toggle_button)
                .into_any_element(),
        )
    }

    /// Modal dialog for creating, editing, running, pausing, or deleting a
    /// standalone automation.
    pub(super) fn render_automation_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.automation_dialog.as_ref()?;
        let target = dialog.target;
        let is_edit = matches!(target, AutomationDialogTarget::Edit(_));
        let current = match target {
            AutomationDialogTarget::New => None,
            AutomationDialogTarget::Edit(session_id) => self
                .state
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .and_then(|session| session.automation.clone()),
        };
        let running = match target {
            AutomationDialogTarget::New => false,
            AutomationDialogTarget::Edit(session_id) => self.is_automation_running(session_id),
        };
        let prompt_non_empty = !dialog.prompt.read(cx).content().trim().is_empty();
        let schedule_valid = dialog.schedule(cx).is_some();
        let frequency = dialog.frequency;
        let interval_unit = dialog.interval_unit;
        let interval_valid = dialog.interval_minutes(cx).is_some();
        let (weekday, hour, minute) = (dialog.weekday, dialog.hour, dialog.minute);
        let delivery = dialog.delivery;
        let provider = dialog.provider;
        let selected_model = dialog.model.clone();
        let selected_effort = dialog.reasoning_effort.clone();
        let access = dialog.access;
        let provider_available = self.automation_provider_available(provider);
        let theme = Theme::current(cx);
        let weak = cx.entity().downgrade();

        let status_pill = current.as_ref().map(|automation| {
            if running {
                (tr!("automation.status_running"), theme.working())
            } else if !automation.enabled
                && automation.consecutive_failures >= AUTOMATION_MAX_CONSECUTIVE_FAILURES
            {
                (tr!("automation.status_error"), theme.danger)
            } else if automation.enabled {
                (tr!("automation.status_active"), theme.success)
            } else {
                (tr!("automation.status_paused"), theme.text_secondary)
            }
        });

        let chip = |id: &'static str, label: String, open: bool| {
            MenuChip::new(id)
                .label(label)
                .selected(open)
                .min_w_0()
                .max_w(px(260.0))
        };
        let menu = |id: &'static str,
                    label: String,
                    handle: &ContextMenuHandle,
                    items: Vec<(String, bool, AutomationMenuApply)>| {
            let items = Rc::new(items);
            let weak = weak.clone();
            dropdown_menu_with_priority(
                chip(id, label, handle.is_open()),
                SharedString::from(format!("{id}-menu")),
                handle,
                MenuAlign::BelowRight,
                AUTOMATION_DIALOG_MENU_PRIORITY,
                move |_| {
                    items
                        .iter()
                        .map(|(label, selected, apply)| {
                            let weak = weak.clone();
                            let apply = apply.clone();
                            MenuItem::new(label.clone(), move |_, cx| {
                                let _ = weak.update(cx, |raku, cx| apply(raku, cx));
                            })
                            .selected(*selected)
                        })
                        .collect()
                },
            )
        };

        let frequency_handle = self.menu_handle("automation-frequency-menu", cx);
        let frequency_field = menu(
            "automation-frequency",
            frequency.label(),
            &frequency_handle,
            AutomationFrequency::ALL
                .iter()
                .map(|&option| {
                    let apply: AutomationMenuApply = Rc::new(move |raku, cx| {
                        raku.update_automation_dialog(cx, |dialog| dialog.frequency = option);
                    });
                    (option.label(), option == frequency, apply)
                })
                .collect(),
        );

        let unit_handle = self.menu_handle("automation-interval-unit-menu", cx);
        let unit_field = menu(
            "automation-interval-unit",
            interval_unit.label(),
            &unit_handle,
            AutomationIntervalUnit::ALL
                .iter()
                .map(|&option| {
                    let apply: AutomationMenuApply = Rc::new(move |raku, cx| {
                        raku.update_automation_dialog(cx, |dialog| dialog.interval_unit = option);
                    });
                    (option.label(), option == interval_unit, apply)
                })
                .collect(),
        );
        let interval_field = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(
                div()
                    .w(px(56.0))
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .bg(theme.field)
                    .border_color(if interval_valid {
                        theme.border_strong
                    } else {
                        theme.danger
                    })
                    .flex()
                    .items_center()
                    .text_size(sp(13.0))
                    .line_height(sp(16.0))
                    .text_color(theme.text)
                    .child(dialog.interval.clone()),
            )
            .child(unit_field)
            .into_any_element();

        let weekday_handle = self.menu_handle("automation-weekday-menu", cx);
        let weekday_field = menu(
            "automation-weekday",
            automation_weekday_label(weekday),
            &weekday_handle,
            (0..7u8)
                .map(|option| {
                    let apply: AutomationMenuApply = Rc::new(move |raku, cx| {
                        raku.update_automation_dialog(cx, |dialog| dialog.weekday = option);
                    });
                    (automation_weekday_label(option), option == weekday, apply)
                })
                .collect(),
        );

        let mut times = (0..24 * 60)
            .step_by(AUTOMATION_TIME_STEP_MINUTES as usize)
            .map(|total: u16| ((total / 60) as u8, (total % 60) as u8))
            .collect::<Vec<_>>();
        if !times.contains(&(hour, minute)) {
            times.push((hour, minute));
            times.sort_unstable();
        }
        let time_handle = self.menu_handle("automation-time-menu", cx);
        let time_weak = weak.clone();
        let time_field = scrollable_dropdown_menu_with_priority(
            chip(
                "automation-time",
                automation_time_label(hour, minute),
                time_handle.is_open(),
            ),
            "automation-time-menu",
            &time_handle,
            MenuAlign::BelowRight,
            AUTOMATION_DIALOG_MENU_PRIORITY,
            px(176.0),
            move |_| {
                times
                    .iter()
                    .map(|&(option_hour, option_minute)| {
                        let weak = time_weak.clone();
                        MenuItem::new(
                            automation_time_label(option_hour, option_minute),
                            move |_, cx| {
                                let _ = weak.update(cx, |raku, cx| {
                                    raku.update_automation_dialog(cx, |dialog| {
                                        dialog.hour = option_hour;
                                        dialog.minute = option_minute;
                                    });
                                });
                            },
                        )
                        .selected((option_hour, option_minute) == (hour, minute))
                    })
                    .collect()
            },
        );

        let delivery_handle = self.menu_handle("automation-delivery-menu", cx);
        let delivery_field = menu(
            "automation-delivery",
            automation_delivery_label(delivery),
            &delivery_handle,
            [
                AutomationDeliveryMode::Always,
                AutomationDeliveryMode::OnlyWhenChanged,
            ]
            .into_iter()
            .map(|option| {
                let apply: AutomationMenuApply = Rc::new(move |raku, cx| {
                    raku.update_automation_dialog(cx, |dialog| dialog.delivery = option);
                });
                (automation_delivery_label(option), option == delivery, apply)
            })
            .collect(),
        );

        let mut provider_options = ProviderKind::ALL
            .into_iter()
            .filter(|&candidate| self.automation_provider_available(candidate))
            .map(|candidate| (candidate, true))
            .collect::<Vec<_>>();
        if !provider_options
            .iter()
            .any(|(candidate, _)| *candidate == provider)
        {
            provider_options.push((provider, false));
        }
        let provider_handle = self.menu_handle("automation-provider-menu", cx);
        let provider_weak = weak.clone();
        let provider_label = if provider_available {
            provider.display_name().to_owned()
        } else {
            tr!(
                "automation.provider_unavailable",
                name = provider.display_name()
            )
        };
        let provider_field = dropdown_menu_with_priority(
            chip(
                "automation-provider",
                provider_label,
                provider_handle.is_open(),
            )
            .when(!provider_available, |chip| {
                chip.icon("icons/alert.svg", theme.danger)
            }),
            "automation-provider-menu",
            &provider_handle,
            MenuAlign::BelowRight,
            AUTOMATION_DIALOG_MENU_PRIORITY,
            move |_| {
                provider_options
                    .iter()
                    .map(|&(option, available)| {
                        let weak = provider_weak.clone();
                        MenuItem::new(option.display_name(), move |_, cx| {
                            let _ = weak.update(cx, |raku, cx| {
                                raku.set_automation_dialog_provider(option, cx);
                            });
                        })
                        .selected(option == provider)
                        .disabled(!available)
                    })
                    .collect()
            },
        );

        let probe = self.provider_probe(provider);
        let model_options = probe
            .map(|probe| {
                probe
                    .models
                    .iter()
                    .map(|candidate| {
                        let label = match &candidate.sub_provider {
                            Some(sub) => format!("{sub} · {}", candidate.name),
                            None => candidate.name.clone(),
                        };
                        (candidate.id.clone(), label)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let model_label = self.model_display_name(provider, selected_model.as_deref());
        let model_handle = self.menu_handle("automation-model-menu", cx);
        let model_weak = weak.clone();
        let menu_selected_model = selected_model.clone();
        let model_field = scrollable_dropdown_menu_with_priority(
            chip("automation-model", model_label, model_handle.is_open())
                .disabled(model_options.is_empty()),
            "automation-model-menu",
            &model_handle,
            MenuAlign::BelowRight,
            AUTOMATION_DIALOG_MENU_PRIORITY,
            px(240.0),
            move |_| {
                model_options
                    .iter()
                    .map(|(id, label)| {
                        let weak = model_weak.clone();
                        let model_id = id.clone();
                        MenuItem::new(label.clone(), move |_, cx| {
                            let model_id = model_id.clone();
                            let _ = weak.update(cx, |raku, cx| {
                                raku.set_automation_dialog_model(model_id, cx);
                            });
                        })
                        .selected(menu_selected_model.as_deref() == Some(id.as_str()))
                    })
                    .collect()
            },
        );

        let effort_row_data = probe
            .and_then(|probe| probe.model(selected_model.as_deref()?))
            .filter(|candidate| !candidate.reasoning_efforts.is_empty())
            .and_then(|candidate| {
                let effective = side_chat::resolve_side_chat_reasoning_effort(
                    candidate,
                    selected_effort.as_deref(),
                )?;
                let label = candidate
                    .reasoning_efforts
                    .iter()
                    .find(|option| option.id == effective)?
                    .label
                    .clone();
                Some((
                    effective.to_owned(),
                    label,
                    candidate.reasoning_efforts.clone(),
                ))
            });

        let access_handle = self.menu_handle("automation-access-menu", cx);
        let access_field = menu(
            "automation-access",
            automation_access_mode_label(access),
            &access_handle,
            [
                AutomationAccessMode::ReadOnly,
                AutomationAccessMode::ReadWrite,
            ]
            .into_iter()
            .map(|option| {
                let apply: AutomationMenuApply = Rc::new(move |raku, cx| {
                    raku.update_automation_dialog(cx, |dialog| dialog.access = option);
                });
                (
                    automation_access_mode_label(option),
                    option == access,
                    apply,
                )
            })
            .collect(),
        );
        let resolved_access = AutomationAccess::resolve(access, provider);
        let access_warning = matches!(resolved_access, AutomationAccess::NoUnattendedMode(_));

        let info = |id: &'static str, focus: &FocusHandle, description: String, warning: bool| {
            let description = SharedString::from(description);
            let icon = div()
                .id(id)
                .size(px(22.0))
                .flex_none()
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .track_focus(focus)
                .tab_index(0)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .tooltip(Tooltip::text(description.clone()))
                .child(icon(
                    if warning {
                        "icons/alert.svg"
                    } else {
                        "icons/ant/info-circle.svg"
                    },
                    14.0,
                    if warning {
                        theme.warning
                    } else {
                        theme.text_tertiary
                    },
                ));
            if !focus.is_focused(window) || !window.last_input_was_keyboard() {
                return icon;
            }
            icon.relative().child(
                canvas(
                    move |bounds, window, cx| {
                        let view = Tooltip::new(description).build(window, cx);
                        window.set_tooltip(gpui::AnyTooltip {
                            view,
                            mouse_position: bounds.bottom_left(),
                            check_visible_and_update: Rc::new(|_, window, _| {
                                window.is_window_active()
                            }),
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
        };
        let label = |text: String| {
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(2.0))
                .text_size(sp(13.0))
                .line_height(sp(16.0))
                .text_color(theme.text_secondary)
                .child(text)
        };
        let row = |label: Div, control: AnyElement| {
            div()
                .min_h(px(40.0))
                .px(px(12.0))
                .py(px(6.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(label)
                .child(div().flex_none().child(control))
        };

        let mut rows = vec![row(
            label(tr!("automation.schedule_label")),
            frequency_field.into_any_element(),
        )];
        match frequency {
            AutomationFrequency::Interval => {
                rows.push(row(
                    label(tr!("automation.every_label")).when(!interval_valid, |label| {
                        label.gap(px(8.0)).child(
                            div()
                                .text_size(sp(12.0))
                                .text_color(theme.danger)
                                .child(tr!(
                                    "automation.interval_minimum",
                                    count = AUTOMATION_MIN_INTERVAL_MINUTES
                                )),
                        )
                    }),
                    interval_field,
                ));
            }
            AutomationFrequency::Daily => {
                rows.push(row(
                    label(tr!("automation.time_label")),
                    time_field.into_any_element(),
                ));
            }
            AutomationFrequency::Weekly => {
                rows.push(row(
                    label(tr!("automation.day_label")),
                    weekday_field.into_any_element(),
                ));
                rows.push(row(
                    label(tr!("automation.time_label")),
                    time_field.into_any_element(),
                ));
            }
        }
        let delivery_hint = match delivery {
            AutomationDeliveryMode::Always => tr!("automation.delivery_always_hint"),
            AutomationDeliveryMode::OnlyWhenChanged => tr!("automation.delivery_when_changed_hint"),
        };
        rows.push(row(
            label(tr!("automation.delivery_label")).child(info(
                "automation-delivery-info",
                &dialog.delivery_info_focus,
                delivery_hint,
                false,
            )),
            delivery_field.into_any_element(),
        ));
        rows.push(row(
            label(tr!("automation.provider_label")),
            provider_field.into_any_element(),
        ));
        rows.push(row(
            label(tr!("automation.model_label")),
            model_field.into_any_element(),
        ));
        if let Some((effective_effort, effort_label, efforts)) = effort_row_data {
            let effort_handle = self.menu_handle("automation-effort-menu", cx);
            let effort_weak = weak.clone();
            let effort_field = dropdown_menu_with_priority(
                chip("automation-effort", effort_label, effort_handle.is_open()),
                "automation-effort-menu",
                &effort_handle,
                MenuAlign::BelowRight,
                AUTOMATION_DIALOG_MENU_PRIORITY,
                move |_| {
                    efforts
                        .iter()
                        .map(|option| {
                            let weak = effort_weak.clone();
                            let effort_id = option.id.clone();
                            MenuItem::new(option.label.clone(), move |_, cx| {
                                let effort_id = effort_id.clone();
                                let _ = weak.update(cx, |raku, cx| {
                                    raku.update_automation_dialog(cx, |dialog| {
                                        dialog.reasoning_effort = Some(effort_id);
                                    });
                                });
                            })
                            .selected(option.id == effective_effort)
                        })
                        .collect()
                },
            );
            rows.push(row(
                label(tr!("automation.effort_label")),
                effort_field.into_any_element(),
            ));
        }
        rows.push(row(
            label(tr!("automation.access_label")).child(info(
                "automation-access-info",
                &dialog.access_info_focus,
                resolved_access.hint(),
                access_warning,
            )),
            access_field.into_any_element(),
        ));

        let mut settings = div()
            .mx(px(16.0))
            .mt(px(12.0))
            .rounded(px(10.0))
            .bg(theme.overlay)
            .flex()
            .flex_col();
        for (index, row) in rows.into_iter().enumerate() {
            if index > 0 {
                settings = settings.child(div().mx(px(12.0)).h(px(1.0)).bg(theme.border));
            }
            settings = settings.child(row);
        }

        let can_save = prompt_non_empty && schedule_valid && provider_available;
        let left_actions = if is_edit {
            icon_button("automation-dialog-delete", "icons/trash.svg", theme)
                .track_focus(&dialog.delete_focus)
                .tab_index(0)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .tooltip(Tooltip::text(tr!("automation.delete")))
                .on_activation(cx, |raku, window, cx| {
                    raku.delete_from_automation_dialog(window, cx);
                })
                .into_any_element()
        } else {
            div()
                .id("automation-dialog-cancel")
                .track_focus(&dialog.cancel_focus)
                .tab_index(0)
                .h(px(28.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .flex()
                .items_center()
                .cursor_default()
                .text_size(sp(12.5))
                .text_color(theme.text_secondary)
                .hover(|style| style.bg(theme.overlay).text_color(theme.text))
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .on_activation(cx, |raku, window, cx| {
                    raku.close_automation_dialog(window, cx);
                })
                .child(tr!("common.cancel"))
                .into_any_element()
        };

        let run_button = (!is_edit).then(|| {
            div()
                .id("automation-dialog-run-now")
                .track_focus(&dialog.run_now_focus)
                .tab_index(0)
                .h(px(28.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(theme.border_strong)
                .flex()
                .items_center()
                .gap(px(5.0))
                .cursor_default()
                .text_size(sp(12.5))
                .text_color(if can_save {
                    theme.text
                } else {
                    theme.text_ghost
                })
                .focus_visible(|style| style.border_color(theme.accent))
                .when(can_save, |button| {
                    button
                        .hover(|style| style.bg(theme.overlay))
                        .active(|style| style.bg(theme.overlay_strong))
                        .on_activation(cx, |raku, window, cx| {
                            raku.confirm_automation_dialog(true, window, cx);
                        })
                })
                .child(icon(
                    "icons/ant/play.svg",
                    12.0,
                    if can_save {
                        theme.text_secondary
                    } else {
                        theme.text_ghost
                    },
                ))
                .child(tr!("automation.create_and_run"))
        });

        let save_label = if is_edit {
            tr!("automation.save")
        } else {
            tr!("automation.create")
        };
        let save_button = div()
            .id("automation-dialog-save")
            .track_focus(&dialog.save_focus)
            .tab_index(0)
            .h(px(28.0))
            .px(px(12.0))
            .rounded(px(7.0))
            .bg(if can_save {
                theme.inverse
            } else {
                theme.overlay
            })
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_default()
            .text_size(sp(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if can_save {
                theme.on_inverse
            } else {
                theme.text_ghost
            })
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .child(SharedString::from(save_label))
            .child(div().text_size(sp(11.0)).opacity(0.6).child("⌘↩"))
            .when(can_save, |button| {
                button
                    .hover(|style| style.opacity(0.9))
                    .active(|style| style.opacity(0.8))
                    .on_activation(cx, |raku, window, cx| {
                        raku.confirm_automation_dialog(false, window, cx);
                    })
            });

        let header_title = if is_edit {
            tr!("automation.dialog_edit_title")
        } else {
            tr!("automation.dialog_new_title")
        };

        let card = div()
            .id("automation-dialog-card")
            .key_context(DIALOG_CONTEXT)
            .track_focus(&dialog.card_focus)
            .on_action(
                cx.listener(|raku, _: &ConfirmAutomationDialog, window, cx| {
                    raku.confirm_automation_dialog(false, window, cx);
                }),
            )
            .on_action(
                cx.listener(|raku, _: &DismissAutomationDialog, window, cx| {
                    raku.close_automation_dialog(window, cx);
                }),
            )
            .tab_group()
            .tab_stop(false)
            .w_full()
            .max_w(px(476.0))
            .overflow_hidden()
            .rounded(px(18.0))
            .bg(theme.composer)
            .shadow_xl()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, {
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
                    .child(icon("icons/ant/alarm-clock.svg", 15.0, theme.text))
                    .child(div().font_weight(FontWeight::MEDIUM).child(header_title))
                    .when_some(status_pill, |header, (label, color)| {
                        header.child(
                            div()
                                .flex_none()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(9.0))
                                .bg(theme.overlay)
                                .text_size(sp(12.0))
                                .text_color(color)
                                .child(label),
                        )
                    }),
            )
            .child(
                div()
                    .px(px(16.0))
                    .pb(px(5.0))
                    .text_size(sp(12.0))
                    .text_color(theme.text_tertiary)
                    .child(tr!("automation.prompt_label")),
            )
            .child(
                div()
                    .relative()
                    .mx(px(16.0))
                    .py(px(6.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.field)
                    .child(dialog.prompt.clone()),
            )
            .child(settings)
            .child(div().mt(px(14.0)).h(px(1.0)).bg(theme.border))
            .child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(left_actions)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .children(run_button)
                            .child(save_button),
                    ),
            );

        let scrim = if theme.is_dark {
            gpui::hsla(0.0, 0.0, 0.0, 0.34)
        } else {
            gpui::hsla(0.0, 0.0, 0.0, 0.16)
        };
        let layer = div()
            .id("automation-dialog-layer")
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
                cx.listener(|raku, _, window, cx| raku.close_automation_dialog(window, cx)),
            )
            .child(card);

        Some(
            gpui::deferred(layer)
                .with_priority(AUTOMATION_DIALOG_PRIORITY)
                .into_any_element(),
        )
    }
}

pub(super) fn automation_header_tooltip(
    automation: &SessionAutomation,
    running: bool,
    model_label: &str,
) -> String {
    let mut parts = Vec::new();
    if running {
        parts.push(tr!("automation.header_running"));
    } else if automation.enabled {
        parts.push(automation_schedule_label(automation.schedule));
    } else if automation.consecutive_failures >= AUTOMATION_MAX_CONSECUTIVE_FAILURES {
        parts.push(tr!("automation.status_error"));
    } else {
        parts.push(tr!("automation.status_paused"));
    }
    parts.push(automation_delivery_label(automation.delivery));
    parts.push(model_label.to_owned());
    if let Some(last) = automation.last_checked_at {
        parts.push(tr!(
            "automation.last_run",
            time = format_automation_timestamp(last)
        ));
    }
    if automation.enabled
        && let Some(next) = automation.next_run_at
    {
        parts.push(tr!(
            "automation.next_run",
            time = format_automation_timestamp(next)
        ));
    }
    parts.join(" · ")
}
