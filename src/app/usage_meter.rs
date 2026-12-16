//! The usage meter under the composer: a circular context-window gauge that
//! opens a panel with the session's context occupancy and the account's
//! rate-limit lanes, mirroring Claude Code's `/usage` rows. Context numbers
//! stream in from every provider transport that reports them; plan lanes come
//! from the Claude OAuth endpoint (fetched off-thread in [`crate::usage`]),
//! Codex's own rate-limit notifications, OpenCode Go's usage endpoint for
//! Pi tasks on an `opencode-go/*` model, and `agy /usage` for the selected
//! Antigravity task's model group. Frames read only snapshots stored on the
//! entity.

use gpui::{PathBuilder, relative};

use super::*;
use crate::usage::{PlanUsage, format_tokens, reset_label};

const USAGE_METER_MENU_ID: &str = "usage-meter";

/// Top-level providers with a single account-wide plan fetcher. Codex
/// additionally refreshes live from its own stream notifications.
pub(super) const PLAN_USAGE_PROVIDERS: [ProviderKind; 2] =
    [ProviderKind::Claude, ProviderKind::Codex];

/// Quota group within Antigravity's `/usage` report so switching between two
/// Gemini models (or between Claude and GPT) reuses the same cached snapshot.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum AntigravityUsageGroup {
    Gemini,
    ThirdParty,
    Other(Option<String>),
}

impl AntigravityUsageGroup {
    pub(super) fn for_model(model: Option<&str>) -> Self {
        match model.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) if m.starts_with("gemini-") => Self::Gemini,
            Some(m) if m.starts_with("claude-") || m.starts_with("gpt-") => Self::ThirdParty,
            other => Self::Other(other.map(str::to_owned)),
        }
    }

    fn representative_model(&self) -> Option<String> {
        match self {
            Self::Gemini => Some("gemini-3.8-flash".to_owned()),
            Self::ThirdParty => Some("claude-sonnet-5-5".to_owned()),
            Self::Other(model) => model.clone(),
        }
    }
}

/// Cache key for an account-level plan snapshot. Top-level providers hold one
/// account per binary; Pi routes to many upstreams, and only its OpenCode Go
/// key (Go or Go Plus) has a quota endpoint, shared by every Go model.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum PlanUsageKey {
    Provider(ProviderKind),
    PiOpenCodeGo,
    /// Antigravity's quota is split by model group (Gemini models; Claude and
    /// GPT models), so its snapshot is keyed by quota group rather than exact
    /// model id. `Other(None)` is agy's own default, which shows every group.
    Antigravity(AntigravityUsageGroup),
}

impl PlanUsageKey {
    pub(super) fn provider(&self) -> ProviderKind {
        match self {
            Self::Provider(provider) => *provider,
            Self::PiOpenCodeGo => ProviderKind::Pi,
            Self::Antigravity(_) => ProviderKind::Antigravity,
        }
    }
}

/// Whether a Pi `provider/model` id routes through OpenCode Go.
fn is_pi_opencode_go_model(model: &str) -> bool {
    model
        .trim()
        .split_once('/')
        .is_some_and(|(upstream, _)| upstream == crate::usage::PI_OPENCODE_GO_PROVIDER)
}

/// Refresh cadences for the plan snapshots. Quota moves only when turns run,
/// so idle refreshes stay rare; a settled turn or a just-opened panel asks
/// sooner.
const PLAN_USAGE_REFRESH: Duration = Duration::from_secs(300);
const PLAN_USAGE_REFRESH_STALE: Duration = Duration::from_secs(30);
const PLAN_USAGE_RETRY: Duration = Duration::from_secs(90);

impl Raku {
    pub(super) fn plan_usage_key_for_session(
        &self,
        session: &AgentSession,
    ) -> Option<PlanUsageKey> {
        // A group's own provider is only its first member's at creation; the
        // members' sessions are what spend quota.
        if session.is_group() {
            return None;
        }
        match session.provider {
            provider if PLAN_USAGE_PROVIDERS.contains(&provider) => {
                Some(PlanUsageKey::Provider(provider))
            }
            ProviderKind::Pi
                if self
                    .model_for_session(session)
                    .is_some_and(is_pi_opencode_go_model) =>
            {
                Some(PlanUsageKey::PiOpenCodeGo)
            }
            ProviderKind::Antigravity => Some(PlanUsageKey::Antigravity(
                AntigravityUsageGroup::for_model(self.model_for_session(session)),
            )),
            _ => None,
        }
    }

    /// Start background fetches of any plan meters whose snapshot is due.
    /// The slow maintenance clock and explicit panel-open requests call this;
    /// guards keep it to one in-flight fetch per meter key.
    pub(super) fn maybe_refresh_plan_usage(&mut self, cx: &mut Context<Self>) {
        // Disabling a provider only stops it backing new sessions; a session
        // already locked to it keeps running, and while one is selected its
        // usage panel still owes the account meters. Without this the panel
        // would show its loading skeleton forever: fetchable provider, no
        // snapshot, and no fetch ever allowed to start.
        let selected_provider = self
            .selected_session()
            .filter(|session| !session.is_group())
            .map(|session| session.provider);
        let mut keys = Vec::with_capacity(PLAN_USAGE_PROVIDERS.len() + 1);
        for provider in PLAN_USAGE_PROVIDERS {
            if self.provider_enabled(provider) || selected_provider == Some(provider) {
                keys.push(PlanUsageKey::Provider(provider));
            }
        }
        // Pi's upstream and Antigravity's model group are per task, so their
        // quota is fetched only while a task that spends it is selected.
        if let Some(key @ (PlanUsageKey::PiOpenCodeGo | PlanUsageKey::Antigravity(_))) = self
            .selected_session()
            .and_then(|session| self.plan_usage_key_for_session(session))
        {
            keys.push(key);
        }

        for key in keys {
            if self.plan_usage_pending.contains(&key) {
                continue;
            }
            let provider = key.provider();
            let interval = if self.plan_usage_error.contains_key(&key) {
                // Turn events already keep the meter current (a Claude setup
                // token is refused by the endpoint), so a failing endpoint
                // need not be retried soon.
                if self.plan_usage.contains_key(&key) {
                    PLAN_USAGE_REFRESH
                } else {
                    PLAN_USAGE_RETRY
                }
            } else if self.plan_usage_stale.contains(&key) {
                PLAN_USAGE_REFRESH_STALE
            } else {
                PLAN_USAGE_REFRESH
            };
            if self
                .plan_usage_checked_at
                .get(&key)
                .is_some_and(|checked| checked.elapsed() < interval)
            {
                continue;
            }
            self.plan_usage_pending.insert(key.clone());
            let tx = self.plan_usage_tx.clone();
            let event_wake = self.event_wake_tx.clone();
            let claude_version = self
                .provider_versions
                .get(&ProviderKind::Claude)
                .cloned()
                .flatten();
            let binary_override = self.state.provider_binary_overrides.get(&provider).cloned();
            // The daemon routes Pi by upstream; any Go model id selects it.
            let model = match &key {
                PlanUsageKey::Provider(_) => None,
                PlanUsageKey::PiOpenCodeGo => {
                    Some(format!("{}/", crate::usage::PI_OPENCODE_GO_PROVIDER))
                }
                // The daemon keeps only this quota group's lanes.
                PlanUsageKey::Antigravity(group) => group.representative_model(),
            };
            let daemon = self.daemon.client();
            cx.background_executor()
                .spawn(async move {
                    let result = match daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        raku_client::Command::FetchPlanUsage {
                            provider,
                            binary_override,
                            cli_version: claude_version,
                            model,
                            session_file: None,
                        },
                    ) {
                        Ok(raku_client::ResponsePayload::PlanUsage { usage }) => Ok(usage),
                        Ok(_) => Err(anyhow::anyhow!(
                            "the daemon returned an invalid plan usage response"
                        )),
                        Err(error) => Err(error),
                    };
                    if tx
                        .send((key, result.map_err(|error| format!("{error:#}"))))
                        .is_ok()
                    {
                        signal_event_pump(&event_wake);
                    }
                })
                .detach();
        }
    }

    pub(super) fn drain_plan_usage_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok((key, result)) = self.plan_usage_events.try_recv() {
            self.plan_usage_pending.remove(&key);
            self.plan_usage_stale.remove(&key);
            self.plan_usage_checked_at
                .insert(key.clone(), Instant::now());
            match result {
                Ok(Some(usage)) => {
                    changed |= self.plan_usage.get(&key) != Some(&usage)
                        || self.plan_usage_error.contains_key(&key)
                        || self.plan_usage_unconfigured.contains(&key);
                    self.plan_usage.insert(key.clone(), usage);
                    self.plan_usage_error.remove(&key);
                    self.plan_usage_unconfigured.remove(&key);
                }
                Ok(None) => {
                    let had_usage = self.plan_usage.remove(&key).is_some();
                    let had_error = self.plan_usage_error.remove(&key).is_some();
                    let newly_unconfigured = self.plan_usage_unconfigured.insert(key);
                    changed |= had_usage || had_error || newly_unconfigured;
                }
                Err(error) => {
                    let was_unconfigured = self.plan_usage_unconfigured.remove(&key);
                    changed |= self.plan_usage_error.get(&key) != Some(&error) || was_unconfigured;
                    // Keep any previous snapshot; stale meters with reset
                    // times still self-correct visually.
                    self.plan_usage_error.insert(key, error);
                }
            }
        }
        changed
    }

    /// Whether the footer shows the gauge. Always true with a task
    /// selected — an empty ring is the honest "nothing measured yet" state,
    /// and hiding it would make the control feel intermittent. A group chat
    /// has no gauge: its members each run their own context and may spend
    /// different accounts, so no single ring or plan describes the group.
    pub(super) fn usage_meter_available(&self) -> bool {
        self.selected_session()
            .is_some_and(|session| !session.is_group())
    }

    /// Primary modifier + U: toggle the usage panel as if its footer trigger were clicked.
    pub(super) fn toggle_usage_panel_action(
        &mut self,
        _: &ToggleUsagePanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.is_some() || !self.usage_meter_available() {
            return;
        }
        let menus = self.menus.borrow();
        let Some(handle) = menus.get(USAGE_METER_MENU_ID).cloned() else {
            return;
        };
        // A keyboard toggle produces no mouse-down for another open menu's
        // dismiss-on-down-out to see, so close the rest here.
        let other_open: Vec<_> = menus
            .iter()
            .filter(|(id, other)| id.as_ref() != USAGE_METER_MENU_ID && other.is_open())
            .map(|(_, other)| other.clone())
            .collect();
        drop(menus);
        window.defer(cx, move |window, cx| {
            for menu in other_open {
                menu.close(window, cx);
            }
            crate::ui::menu::toggle_popover(&handle, MenuAlign::AboveRight, window, cx);
        });
    }

    /// The footer's circular context gauge plus its anchored panel. `None`
    /// while there is nothing to show for the selected session's provider.
    pub(super) fn render_usage_meter(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.usage_meter_available() {
            return None;
        }
        let session = self.selected_session()?;
        let provider = session.provider;
        let waiting_for_context = session.context_usage_pending;
        let context = self.last_known_context_usage(session);
        // Zero means the provider priced nothing (a subscription route, or no
        // turn yet); a "$0.00" row would read as a real bill.
        let session_cost = session.session_cost.filter(|cost| *cost > 0.0);
        let theme = Theme::current(cx);
        let key = self.plan_usage_key_for_session(session);
        let usage_url = plan_usage_settings_url(provider, self.model_for_session(session));
        let plan = key
            .as_ref()
            .and_then(|key| self.plan_usage.get(key))
            .cloned();
        let error = key
            .as_ref()
            .and_then(|key| self.plan_usage_error.get(key))
            .cloned();
        // Fetchable but nothing cached yet: the panel shows a skeleton
        // whether the fetch is already in flight or lands on the next tick.
        let plan_loading = plan.is_none()
            && error.is_none()
            && match &key {
                Some(key) => !self.plan_usage_unconfigured.contains(key),
                None => false,
            };

        let weak = cx.entity().downgrade();
        let handle = self.menu_handle_with(USAGE_METER_MENU_ID, cx, move |open, window, cx| {
            if open {
                let mut card_focus = None;
                let _ = weak.update(cx, |this, cx| {
                    // An opening panel wants fresh numbers; the pump honors
                    // the stale flag on its next tick once the backoff allows.
                    if let Some(key) = this
                        .selected_session()
                        .and_then(|session| this.plan_usage_key_for_session(session))
                    {
                        this.plan_usage_stale.insert(key);
                    }
                    this.maybe_refresh_plan_usage(cx);
                    card_focus = this
                        .menus
                        .borrow()
                        .get(USAGE_METER_MENU_ID)
                        .map(|handle| handle.focus_handle().clone());
                    cx.notify();
                });
                // The card is deferred, so its focus handle joins the
                // dispatch tree only after the deferred draw — the same
                // two-frame wait the menus use. Focused, the card's menu
                // context is what lets `escape` dismiss it.
                if let Some(focus) = card_focus {
                    window.on_next_frame(move |window, _| {
                        window.on_next_frame(move |window, cx| window.focus(&focus, cx));
                    });
                }
            } else {
                let mut composer_focus = None;
                let _ = weak.update(cx, |this, cx| {
                    composer_focus = Some(this.composer.read(cx).focus());
                    cx.notify();
                });
                if let Some(focus) = composer_focus {
                    window.focus(&focus, cx);
                }
            }
        });

        let percent = context.and_then(context_percent);
        let fill = match percent {
            Some(percent) if percent >= 95.0 => theme.danger,
            Some(percent) if percent >= 80.0 => theme.warning,
            _ => theme.gauge,
        };
        let trigger = div()
            .id("usage-meter")
            .h(px(20.0))
            .px(px(5.0))
            .rounded(px(5.0))
            .flex()
            .items_center()
            .flex_none()
            .cursor_default()
            .hover(|element| element.bg(theme.overlay))
            .when(handle.is_open(), |element| element.bg(theme.overlay_strong))
            .when(!handle.is_open(), |element| {
                let tooltip = match (&error, percent) {
                    (Some(error), _) => {
                        SharedString::from(tr!("usage.refresh_failed", error = error))
                    }
                    (None, Some(percent)) => SharedString::from(tr!(
                        "usage.context_used",
                        percent = format!("{percent:.0}"),
                        shortcut = crate::platform::primary_shortcut("⌘U", "Ctrl+U"),
                    )),
                    (None, None) => SharedString::from(tr!(
                        "usage.shortcut",
                        shortcut = crate::platform::primary_shortcut("⌘U", "Ctrl+U"),
                    )),
                };
                element.tooltip(Tooltip::text(tooltip))
            })
            .child(context_gauge(percent, theme.border_strong, fill));

        Some(popover(
            trigger,
            &handle,
            MenuAlign::AboveRight,
            move |handle, _, cx| {
                let panel = usage_panel(
                    handle,
                    usage_url,
                    context,
                    waiting_for_context,
                    session_cost,
                    plan.clone(),
                    error.as_deref(),
                    plan_loading,
                    cx,
                );
                panel.into_any_element()
            },
        ))
    }
}

/// Fraction of the window in use, capped at 100%. A provider
/// can report a lifetime/cumulative token counter that exceeds the
/// model's window; the context can never be more than fully used, so anything
/// past the window reads as full rather than an impossible percentage.
/// Fold a partial snapshot into the panel's: lanes it reports replace the
/// same-labelled rows in place, new lanes append, and rows or a plan name it
/// does not carry survive. When the plan tier itself changes (e.g. account
/// switch), replace the snapshot wholesale so stale rows drop immediately;
/// returns `true` when that happened so the caller can trigger a full refresh.
pub(super) fn merge_plan_usage(existing: &mut PlanUsage, update: PlanUsage) -> bool {
    if let (Some(old), Some(new)) = (&existing.plan_label, &update.plan_label)
        && old != new
    {
        *existing = update;
        return true;
    }
    if update.plan_label.is_some() {
        existing.plan_label = update.plan_label;
    }
    for window in update.windows {
        match existing
            .windows
            .iter_mut()
            .find(|row| row.label == window.label)
        {
            Some(row) => *row = window,
            None => existing.windows.push(window),
        }
    }
    false
}

/// USD with cent precision; sub-cent spend reads as "< $0.01" rather than a
/// misleading "$0.00".
fn format_session_cost(cost: f64) -> String {
    if cost < 0.01 {
        "< $0.01".to_owned()
    } else if cost < 1000.0 {
        format!("${cost:.2}")
    } else {
        format!("${cost:.0}")
    }
}

fn context_percent(usage: ContextUsage) -> Option<f64> {
    usage
        .window
        .filter(|window| *window > 0)
        .map(|window| (usage.tokens as f64 * 100.0 / window as f64).min(100.0))
}

/// The trigger glyph: a ring whose arc fills clockwise from 12 o'clock as the
/// context window does, over a faint full ring. An unknown fraction draws the
/// track alone. This is Zed's `CircularProgress` drawing sized for the footer
/// — `PathBuilder::stroke` arcs, which lyon tessellates correctly where a
/// hand-built annulus fill does not survive GPUI's fill rule.
fn context_gauge(percent: Option<f64>, track: Hsla, fill: Hsla) -> impl IntoElement {
    const SIZE: f32 = 13.0;
    const STROKE: f32 = 2.5;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let radius = px((SIZE - STROKE) / 2.0);

            // A full circle is two 180° arcs; lyon rejects a single
            // zero-length one.
            let full_circle = |builder: &mut PathBuilder| {
                builder.move_to(point(center.x + radius, center.y));
                builder.arc_to(
                    point(radius, radius),
                    px(0.0),
                    false,
                    true,
                    point(center.x - radius, center.y),
                );
                builder.arc_to(
                    point(radius, radius),
                    px(0.0),
                    false,
                    true,
                    point(center.x + radius, center.y),
                );
                builder.close();
            };

            let mut track_builder = PathBuilder::stroke(px(STROKE));
            full_circle(&mut track_builder);
            if let Ok(path) = track_builder.build() {
                window.paint_path(path, track);
            }

            let Some(percent) = percent else {
                return;
            };
            // Keep a visible sliver for a nearly-empty context.
            let fraction = ((percent / 100.0) as f32).clamp(0.0, 1.0).max(0.05);
            let mut arc_builder = PathBuilder::stroke(px(STROKE));
            if fraction >= 0.999 {
                full_circle(&mut arc_builder);
            } else {
                let start = -std::f32::consts::FRAC_PI_2;
                let angle = start + fraction * std::f32::consts::TAU;
                arc_builder.move_to(point(center.x, center.y - radius));
                arc_builder.arc_to(
                    point(radius, radius),
                    px(0.0),
                    fraction > 0.5,
                    true,
                    point(
                        center.x + radius * angle.cos(),
                        center.y + radius * angle.sin(),
                    ),
                );
            }
            if let Ok(path) = arc_builder.build() {
                window.paint_path(path, fill);
            }
        },
    )
    .w(px(SIZE))
    .h(px(SIZE))
    .flex_none()
}

fn plan_usage_settings_url(provider: ProviderKind, _model: Option<&str>) -> Option<&'static str> {
    match provider {
        ProviderKind::Claude => Some("https://claude.ai/settings/usage"),
        ProviderKind::Codex => Some("https://chatgpt.com/codex/settings/usage"),
        _ => None,
    }
}

fn usage_panel(
    handle: &ContextMenuHandle,
    usage_url: Option<&'static str>,
    context: Option<ContextUsage>,
    waiting_for_context: bool,
    session_cost: Option<f64>,
    plan: Option<PlanUsage>,
    error: Option<&str>,
    plan_loading: bool,
    cx: &App,
) -> Div {
    let theme = Theme::current(cx);
    let now = unix_time() as i64;
    let mut panel = div()
        // Focused on open so the surrounding menu context sees `escape`.
        .track_focus(handle.focus_handle())
        .w(px(320.0))
        .p(px(14.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(if theme.is_dark {
            theme.raised
        } else {
            theme.surface
        })
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .text_size(sp(SMALL_UI_FONT_SIZE))
        .font_weight(DEFAULT_FONT_WEIGHT);

    // The context row always renders; a session with nothing measured yet
    // reads "0" over an empty track, exactly like the CLI's own panel.
    let usage = context.unwrap_or_default();
    let percent = context_percent(usage);
    let value = if waiting_for_context {
        tr!("compaction.waiting_usage")
    } else {
        match (usage.window, percent) {
            (Some(window), Some(percent)) => format!(
                "{} / {} ({percent:.0}%)",
                format_tokens(usage.tokens.min(window)),
                format_tokens(window)
            ),
            // The transport reports occupancy but not the window size.
            _ => format_tokens(usage.tokens),
        }
    };
    panel = panel.child(
        div()
            .flex()
            .flex_col()
            .gap(px(7.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_color(theme.text)
                            .child(tr!("usage.context_window")),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(value)),
                    ),
            )
            .child(meter_bar(&theme, percent.unwrap_or(0.0))),
    );
    if let Some(cost) = session_cost {
        // The caveat is visible text, not a hover-only tooltip: it changes
        // what the number means.
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_color(theme.text)
                                .child(tr!("usage.session_cost")),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_color(theme.text_tertiary)
                                .child(SharedString::from(format_session_cost(cost))),
                        ),
                )
                .child(
                    div()
                        .text_color(theme.text_tertiary)
                        .child(tr!("usage.session_cost_estimate")),
                ),
        );
    }
    if plan.is_some() || error.is_some() || plan_loading {
        panel = panel.child(div().h(px(1.0)).flex_none().bg(theme.border));
    }

    if let Some(plan) = plan {
        let header = match &plan.plan_label {
            Some(label) => tr!("usage.plan_limits_named", plan = label),
            None => tr!("usage.plan_limits"),
        };
        let header_row = div().flex().items_center().gap(px(6.0)).child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_color(theme.text_tertiary)
                .child(SharedString::from(header)),
        );
        panel = panel.child(match usage_url {
            Some(url) => header_row
                .id("plan-usage-link")
                .tab_index(0)
                .rounded(px(4.0))
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .cursor_default()
                .hover(|element| element.opacity(0.8))
                .tooltip(Tooltip::text(tr!("usage.open_account_settings")))
                .on_click(move |_, _, cx| cx.open_url(url))
                .on_key_down(move |event: &KeyDownEvent, _, cx| {
                    if !event.keystroke.modifiers.modified()
                        && matches!(event.keystroke.key.as_str(), "enter" | "space")
                    {
                        cx.open_url(url);
                        cx.stop_propagation();
                    }
                })
                .child(icon("icons/arrow-right.svg", 10.0, theme.text_tertiary))
                .into_any_element(),
            None => header_row.into_any_element(),
        });
        for window in &plan.windows {
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                // A long lane label gives way — truncated
                                // with an ellipsis — rather than pushing the
                                // reset time and percent past the card edge.
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_color(theme.text)
                                    .child(SharedString::from(window.label.clone())),
                            )
                            .children(window.resets_at.map(|resets_at| {
                                div()
                                    .flex_none()
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(reset_label(resets_at, now)))
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(format!("{:.0}%", window.percent))),
                            ),
                    )
                    .child(meter_bar(&theme, window.percent)),
            );
        }
    } else if plan_loading {
        panel = panel.child(plan_skeleton(&theme));
    } else if let Some(error) = error {
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_color(theme.text_tertiary)
                        .child(tr!("usage.plan_limits")),
                )
                .child(
                    div()
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(tr!("usage.unavailable", error = error))),
                ),
        );
    }

    panel
}

/// Placeholder for the plan section while its first fetch is in flight:
/// a header bar and two quota rows, pulsing gently. `with_animation` honors
/// the system's reduce-motion setting on its own.
fn plan_skeleton(theme: &Theme) -> AnyElement {
    let theme = *theme;
    let bar = move |width: f32| {
        div()
            .h(px(9.0))
            .w(px(width))
            .flex_none()
            .rounded(px(4.5))
            .bg(theme.overlay_strong)
    };
    let row = move |label_width: f32, value_width: f32| {
        div()
            .flex()
            .flex_col()
            .gap(px(9.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(bar(label_width))
                    .child(div().flex_1())
                    .child(bar(value_width)),
            )
            .child(
                div()
                    .h(px(3.0))
                    .w_full()
                    .flex_none()
                    .rounded_full()
                    .bg(theme.overlay_strong),
            )
    };
    motion::pulse(Duration::from_millis(1400), move |phase| {
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(bar(132.0))
            .child(row(96.0, 64.0))
            .child(row(120.0, 64.0))
            .opacity(pulsating_between(0.45, 0.9)(phase))
            .into_any_element()
    })
    .every(2)
    .into_any_element()
}

/// A quota bar: full-width track, fill proportional to `percent`. A lane in
/// use keeps a visible sliver even under one percent.
fn meter_bar(theme: &Theme, percent: f64) -> Div {
    let fraction = (percent / 100.0).clamp(0.0, 1.0) as f32;
    let fraction = if fraction > 0.0 {
        fraction.max(0.015)
    } else {
        0.0
    };
    let fill = if percent >= 95.0 {
        theme.danger
    } else if percent >= 80.0 {
        theme.warning
    } else {
        theme.gauge
    };
    div()
        .h(px(3.0))
        .w_full()
        .flex_none()
        .rounded_full()
        .bg(theme.overlay_strong)
        .child(div().h_full().w(relative(fraction)).rounded_full().bg(fill))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_plan_updates_keep_rows_and_plan_name_they_do_not_carry() {
        let row = |label: &str, percent: f64| crate::usage::PlanWindow {
            label: label.to_owned(),
            percent,
            resets_at: Some(1),
        };
        let mut existing = PlanUsage {
            plan_label: Some("Max (20x)".to_owned()),
            windows: vec![
                row("5-hour", 4.0),
                row("Weekly", 50.0),
                row("Weekly Opus", 7.0),
            ],
        };
        merge_plan_usage(
            &mut existing,
            PlanUsage {
                plan_label: None,
                windows: vec![row("Weekly", 53.0), row("5-hour", 10.0), row("New", 1.0)],
            },
        );
        assert_eq!(existing.plan_label.as_deref(), Some("Max (20x)"));
        let rows: Vec<_> = existing
            .windows
            .iter()
            .map(|window| (window.label.as_str(), window.percent))
            .collect();
        assert_eq!(
            rows,
            [
                ("5-hour", 10.0),
                ("Weekly", 53.0),
                ("Weekly Opus", 7.0),
                ("New", 1.0)
            ]
        );
    }

    #[test]
    fn only_opencode_go_pi_models_select_the_go_quota() {
        assert!(is_pi_opencode_go_model("opencode-go/kimi-k2.6"));
        assert!(is_pi_opencode_go_model(" opencode-go/glm-5 "));
        assert!(!is_pi_opencode_go_model("opencode/claude-sonnet-4-5"));
        assert!(!is_pi_opencode_go_model("anthropic/opencode-go"));
        assert!(!is_pi_opencode_go_model("opencode-go"));
    }

    #[test]
    fn antigravity_models_in_the_same_quota_group_share_one_cache_key() {
        assert_eq!(
            AntigravityUsageGroup::for_model(Some("gemini-4-neon")),
            AntigravityUsageGroup::for_model(Some("gemini-3.8-flash"))
        );
        assert_eq!(
            AntigravityUsageGroup::for_model(Some("gemini-pro-orchestrator-neon")),
            AntigravityUsageGroup::Gemini
        );
        assert_eq!(
            AntigravityUsageGroup::for_model(Some("claude-opus-5-5")),
            AntigravityUsageGroup::for_model(Some("gpt-oss-120b-medium"))
        );
        assert_ne!(
            AntigravityUsageGroup::for_model(Some("gemini-4-neon")),
            AntigravityUsageGroup::for_model(Some("claude-opus-5-5"))
        );
        assert_eq!(
            AntigravityUsageGroup::for_model(None),
            AntigravityUsageGroup::Other(None)
        );
    }

    #[test]
    fn session_cost_never_reads_as_a_zero_bill() {
        assert_eq!(format_session_cost(0.004), "< $0.01");
        assert_eq!(format_session_cost(0.0123), "$0.01");
        assert_eq!(format_session_cost(3.456), "$3.46");
        assert_eq!(format_session_cost(1234.4), "$1234");
    }

    #[test]
    fn context_percent_caps_at_full_when_provider_over_reports() {
        // A provider might report lifetime/cumulative session counters that can run
        // far past the model's window; the meter must read "full", never an
        // impossible percentage like 472%.
        let usage = ContextUsage {
            tokens: 4_718_002,
            window: Some(1_000_000),
        };
        assert_eq!(context_percent(usage), Some(100.0));
    }

    #[test]
    fn context_percent_reports_partial_usage_verbatim() {
        let usage = ContextUsage {
            tokens: 250_000,
            window: Some(1_000_000),
        };
        assert_eq!(context_percent(usage), Some(25.0));
    }

    #[test]
    fn context_percent_is_none_without_a_positive_window() {
        assert_eq!(
            context_percent(ContextUsage {
                tokens: 4_718_002,
                window: None,
            }),
            None
        );
        assert_eq!(
            context_percent(ContextUsage {
                tokens: 4_718_002,
                window: Some(0),
            }),
            None
        );
    }

    #[test]
    fn codex_sparse_bucket_updates_preserve_plan_label_and_other_buckets() {
        let row = |label: &str, percent: f64| crate::usage::PlanWindow {
            label: label.to_owned(),
            percent,
            resets_at: Some(1),
        };
        let mut existing = PlanUsage {
            plan_label: Some("Pro Max".into()),
            windows: vec![
                row("5-hour limit", 15.0),
                row("Weekly limit", 40.0),
                row("Weekly · GPT-6-Max", 10.0),
            ],
        };
        assert!(!merge_plan_usage(
            &mut existing,
            PlanUsage {
                plan_label: None,
                windows: vec![row("Weekly · GPT-6-Max", 28.0)],
            },
        ));
        assert_eq!(existing.plan_label.as_deref(), Some("Pro Max"));
        let rows: Vec<_> = existing
            .windows
            .iter()
            .map(|window| (window.label.as_str(), window.percent))
            .collect();
        assert_eq!(
            rows,
            [
                ("5-hour limit", 15.0),
                ("Weekly limit", 40.0),
                ("Weekly · GPT-6-Max", 28.0),
            ]
        );

        // Same plan tier keeps existing rows on partial update.
        assert!(!merge_plan_usage(
            &mut existing,
            PlanUsage {
                plan_label: Some("Pro Max".into()),
                windows: vec![row("5-hour limit", 20.0)],
            },
        ));
        assert_eq!(existing.windows.len(), 3);

        // Switching plan tier drops stale model-scoped rows and replaces label.
        assert!(merge_plan_usage(
            &mut existing,
            PlanUsage {
                plan_label: Some("Plus".into()),
                windows: vec![row("5-hour limit", 5.0)],
            },
        ));
        assert_eq!(existing.plan_label.as_deref(), Some("Plus"));
        assert_eq!(
            existing
                .windows
                .iter()
                .map(|w| (w.label.as_str(), w.percent))
                .collect::<Vec<_>>(),
            [("5-hour limit", 5.0)]
        );
    }
}
