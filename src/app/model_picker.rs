use super::composer::next_picker_highlight;
use super::*;

const WIDTH: f32 = 276.;
const ROW: f32 = 36.;
const HEADER: f32 = 31.;
const GROUP_GAP: f32 = 9.;
const FOOTER: f32 = 40.;
const MAX_LIST_HEIGHT: f32 = 332.;

#[derive(PartialEq)]
pub(super) struct ModelRow {
    pub(super) provider: ProviderKind,
    pub(super) id: SharedString,
    name: SharedString,
    heading: Option<SharedString>,
    favorite: bool,
}

impl ModelRow {
    // A heading belongs to its first model, so row indices are also keyboard indices.
    fn height(&self, first: bool, last: bool) -> f32 {
        let header = if first {
            HEADER
        } else if self.heading.is_some() {
            HEADER + GROUP_GAP
        } else {
            0.
        };
        header + ROW + if last { GROUP_GAP } else { 0. }
    }
}

pub(super) struct ModelPicker {
    rows: Rc<Vec<ModelRow>>,
    scroll: ListState,
    scrollbar: Rc<ScrollbarState>,
    height: f32,
    selected: Option<usize>,
    highlight: Option<usize>,
}

impl Default for ModelPicker {
    fn default() -> Self {
        Self {
            rows: Rc::default(),
            scroll: ListState::new(0, ListAlignment::Top, px(100.)),
            scrollbar: ScrollbarState::new(),
            height: MAX_LIST_HEIGHT,
            selected: None,
            highlight: None,
        }
    }
}

pub(super) struct ModelPickerActions {
    pub(super) navigate: Rc<dyn Fn(&'static str, bool, &mut App)>,
    pub(super) choose: Rc<dyn Fn(ProviderKind, String, &mut Window, &mut App)>,
    pub(super) toggle_favorite: Rc<dyn Fn(ProviderKind, String, &mut App)>,
    pub(super) confirm: Rc<dyn Fn(&mut Window, &mut App)>,
    pub(super) toggle_favorite_cursor: Rc<dyn Fn(&mut App)>,
}

pub(super) fn available(
    probe: &ProviderProbe,
    disabled: &[ProviderKind],
    locked: Option<ProviderKind>,
) -> bool {
    probe.installed
        && match locked {
            Some(kind) => kind == probe.provider,
            None => !disabled.contains(&probe.provider),
        }
}

pub(super) fn picker_has_no_providers(
    probes: &[ProviderProbe],
    disabled: &[ProviderKind],
    locked: Option<ProviderKind>,
    detection_settled: bool,
) -> bool {
    // Until the initial detection pass completes, the seeded probes haven't answered yet.
    detection_settled
        && !probes
            .iter()
            .any(|probe| available(probe, disabled, locked))
}

fn provider_heading(kind: ProviderKind) -> SharedString {
    match kind {
        ProviderKind::Claude => tr!("models.claude_subscription").into(),
        ProviderKind::Codex => tr!("models.chatgpt_subscription").into(),
        _ => kind.display_name().into(),
    }
}

pub(super) fn grouped_models(
    probes: &[ProviderProbe],
    favorites: &[FavoriteModel],
    disabled: &[ProviderKind],
    locked: Option<ProviderKind>,
    query: &str,
) -> Vec<ModelRow> {
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
    let mut pinned = Vec::new();
    for provider in ProviderKind::ALL {
        let Some(probe) = probes
            .iter()
            .find(|p| p.provider == provider && available(p, disabled, locked))
        else {
            continue;
        };
        let heading = provider_heading(provider);
        // Pi can interleave several upstream catalogs. Preserve discovery order
        // within each group, even when adjacent entries belong to different ones.
        let mut groups: Vec<(&str, Vec<ModelRow>)> = Vec::new();
        for model in &probe.models {
            let upstream = model
                .sub_provider
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.eq_ignore_ascii_case(provider.short_name()))
                .unwrap_or("");
            if !query.is_empty() {
                let text = format!(
                    "{} {} {} {} {}",
                    model.name,
                    model.id,
                    provider.short_name(),
                    heading,
                    upstream
                )
                .to_lowercase();
                if !query.split_whitespace().all(|part| text.contains(part)) {
                    continue;
                }
            }
            let pin = favorites
                .iter()
                .position(|fav| fav.provider == provider && fav.model == model.id);
            let row = ModelRow {
                provider,
                id: model.id.clone().into(),
                name: model.name.clone().into(),
                heading: None,
                favorite: pin.is_some(),
            };
            if let Some(rank) = pin {
                pinned.push((rank, row));
            } else if let Some((_, group)) = groups.iter_mut().find(|(name, _)| *name == upstream) {
                group.push(row);
            } else {
                groups.push((upstream, vec![row]));
            }
        }
        for (name, mut group) in groups {
            group[0].heading = Some(if name.is_empty() {
                heading.clone()
            } else {
                format!("{name} · {heading}").into()
            });
            rows.extend(group);
        }
    }
    if !pinned.is_empty() {
        pinned.sort_by_key(|(rank, _)| *rank);
        pinned[0].1.heading = Some(tr!("models.favorites").into());
        rows.splice(..0, pinned.into_iter().map(|(_, row)| row));
    }
    rows
}

impl ModelPicker {
    pub(super) fn cursor(&self) -> Option<usize> {
        self.highlight
            .or(self.selected)
            .or_else(|| (!self.rows.is_empty()).then_some(0))
    }

    pub(super) fn cursor_row(&self) -> Option<(ProviderKind, String)> {
        let index = self.cursor()?;
        let row = self.rows.get(index)?;
        Some((row.provider, row.id.to_string()))
    }

    pub(super) fn navigate(&mut self, direction: &str, by_group: bool) {
        let current = self.highlight.or(self.selected);
        let next = if by_group {
            let headings: Vec<_> = self
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| row.heading.is_some().then_some(i))
                .collect();
            let group = current.and_then(|i| headings.iter().rposition(|start| *start <= i));
            next_picker_highlight(group, headings.len(), direction).map(|i| headings[i])
        } else {
            next_picker_highlight(current, self.rows.len(), direction)
        };
        if let Some(index) = next {
            self.highlight = Some(index);
            self.scroll.scroll_to_reveal_item(index);
        }
    }

    fn replace(
        &mut self,
        rows: Vec<ModelRow>,
        selected: Option<usize>,
        searching: bool,
        reset: bool,
    ) {
        self.replace_with_max_height(rows, selected, searching, reset, MAX_LIST_HEIGHT);
    }

    pub(super) fn replace_with_max_height(
        &mut self,
        rows: Vec<ModelRow>,
        selected: Option<usize>,
        searching: bool,
        reset: bool,
        max_height: f32,
    ) {
        if !reset && *self.rows == rows && selected == self.selected {
            return;
        }
        // A discovery result can insert models above the keyboard cursor.
        // Preserve the exact target, even when two providers share a model ID.
        let previous = self.highlight.and_then(|i| self.rows.get(i));
        self.highlight = if reset {
            None
        } else {
            previous.and_then(|old| {
                rows.iter()
                    .position(|r| r.provider == old.provider && r.id == old.id)
            })
        }
        .or_else(|| (searching && !rows.is_empty()).then_some(0));
        self.selected = selected;
        self.scroll.reset(rows.len());
        let mut height = 0.;
        self.scroll.set_size_hints(
            0..rows.len(),
            rows.iter().enumerate().map(|(i, row)| {
                let h = row.height(i == 0, i + 1 == rows.len());
                height += h;
                Some(px(h))
            }),
        );
        self.height = height.clamp(80., max_height);
        self.rows = Rc::new(rows);
        // On first paint the scroll handle has no viewport yet. Use the known
        // row heights so the selection is visible without a second-frame jump.
        if let Some(index) = self.cursor() {
            let mut remaining = self.height;
            let mut top = index;
            for i in (0..=index).rev() {
                remaining -= self.rows[i].height(i == 0, i + 1 == self.rows.len());
                if remaining < 0. {
                    break;
                }
                top = i;
            }
            self.scroll.scroll_to(ListOffset {
                item_ix: top,
                offset_in_item: px(0.),
            });
        }
    }
}

impl Raku {
    fn locked_model_provider(&self) -> Option<ProviderKind> {
        self.selected_session()
            .filter(|s| !s.messages.is_empty())
            .map(|s| s.provider)
    }

    pub(super) fn refresh_open_model_picker(&mut self, cx: &App) {
        if self
            .menus
            .borrow()
            .get(MODEL_PICKER_MENU_ID)
            .is_some_and(ContextMenuHandle::is_open)
        {
            self.sync_model_picker(false, cx);
        }
    }

    pub(super) fn sync_model_picker(&mut self, reset: bool, cx: &App) {
        let query = self.model_search.read(cx).content().trim();
        let rows = grouped_models(
            &self.probes,
            &self.state.favorite_models,
            &self.state.disabled_providers,
            self.locked_model_provider(),
            query,
        );
        let selected = self.selected_session().and_then(|session| {
            let id = self.catalog_model_id_for_session(session)?;
            rows.iter()
                .position(|row| row.provider == session.provider && row.id.as_ref() == id)
        });
        self.model_picker
            .replace(rows, selected, !query.is_empty(), reset);
    }

    pub(super) fn render_provider_model_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let session = self.selected_session();
        let provider = session.map(|session| session.provider).unwrap_or_default();
        let selected_model = session.and_then(|session| self.catalog_model_id_for_session(session));
        let selected_model_name = self.model_display_name(provider, selected_model);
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

        let weak = cx.weak_entity();
        let toggle = weak.clone();
        let handle = self.menu_handle_with(MODEL_PICKER_MENU_ID, cx, move |open, window, cx| {
            let _ = toggle.update(cx, |this, cx| {
                if open {
                    let locked = this.locked_model_provider();
                    for kind in ProviderKind::ALL {
                        if this
                            .provider_probe(kind)
                            .is_some_and(|p| available(p, &this.state.disabled_providers, locked))
                        {
                            this.refresh_provider_model_discovery(kind);
                        }
                    }
                    this.model_search.update(cx, |input, cx| input.clear(cx));
                    this.sync_model_picker(true, cx);
                } else {
                    window.focus(&this.composer.read(cx).focus(), cx);
                }
                cx.notify();
            });
            if open {
                // Wait until the deferred panel has joined the dispatch tree.
                let weak = toggle.clone();
                window.on_next_frame(move |window, _| {
                    window.on_next_frame(move |window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if !this
                                .menus
                                .borrow()
                                .get(MODEL_PICKER_MENU_ID)
                                .is_some_and(ContextMenuHandle::is_open)
                            {
                                return;
                            }
                            let focus = if this.model_picker_has_no_providers() {
                                this.model_picker_empty_focus.clone()
                            } else {
                                this.model_search.read(cx).focus_handle(cx)
                            };
                            window.focus(&focus, cx);
                        });
                    });
                });
            }
        });
        let trigger = if self.model_picker_has_no_providers() {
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
            move |popover, _, cx| {
                weak.read_with(cx, |this, cx| this.model_picker_panel(popover, &weak, cx))
                    .unwrap_or_else(|_| div().into_any_element())
            },
        )
    }

    fn model_picker_panel(
        &self,
        popover: &ContextMenuHandle,
        weak: &WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let empty_label = if !self.model_search.read(cx).content().trim().is_empty() {
            tr!("models.none_found")
        } else if !self.provider_model_discoveries_pending.is_empty()
            || !self.provider_detection_completed
        {
            tr!("models.loading")
        } else {
            tr!("models.none_reported")
        };
        let nav_owner = weak.clone();
        let choose_owner = weak.clone();
        let fav_owner = weak.clone();
        let confirm_owner = weak.clone();
        let fav_cursor_owner = weak.clone();
        let actions = ModelPickerActions {
            navigate: Rc::new(move |direction, by_group, cx| {
                let _ = nav_owner.update(cx, |this, cx| {
                    this.model_picker.navigate(direction, by_group);
                    cx.notify();
                });
            }),
            choose: Rc::new(move |provider, model_id, _, cx| {
                let _ = choose_owner.update(cx, |this, cx| {
                    this.choose_model(provider, model_id, cx);
                });
            }),
            toggle_favorite: Rc::new(move |provider, model_id, cx| {
                let _ = fav_owner.update(cx, |this, cx| {
                    this.toggle_favorite_model(provider, model_id, cx);
                });
            }),
            confirm: Rc::new(move |_, cx| {
                let _ = confirm_owner.update(cx, |this, cx| {
                    if let Some((provider, model_id)) = this.model_picker.cursor_row() {
                        this.choose_model(provider, model_id, cx);
                    }
                });
            }),
            toggle_favorite_cursor: Rc::new(move |cx| {
                let _ = fav_cursor_owner.update(cx, |this, cx| {
                    if let Some((provider, model_id)) = this.model_picker.cursor_row() {
                        this.toggle_favorite_model(provider, model_id, cx);
                    }
                });
            }),
        };
        render_model_picker_panel(
            &self.model_picker,
            self.model_search.clone(),
            &self.model_picker_empty_focus,
            self.model_picker_has_no_providers(),
            empty_label,
            popover,
            Some(weak.clone()),
            actions,
            cx,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_model_picker_panel(
    picker: &ModelPicker,
    model_search: Entity<TextInput>,
    empty_focus: &FocusHandle,
    no_providers: bool,
    empty_label: String,
    popover: &ContextMenuHandle,
    raku: Option<WeakEntity<Raku>>,
    actions: ModelPickerActions,
    cx: &App,
) -> AnyElement {
    let theme = Theme::current(cx);
    if no_providers && let Some(raku) = raku {
        return model_picker_empty_state(&theme, empty_focus, popover.clone(), raku);
    }
    let rows = picker.rows.clone();
    let selected = picker.selected;
    let highlight = picker.highlight;
    let body = if rows.is_empty() {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .text_color(theme.text_secondary)
            .child(empty_label)
            .into_any_element()
    } else {
        let choose = actions.choose.clone();
        let toggle_favorite = actions.toggle_favorite.clone();
        let handle = popover.clone();
        list(picker.scroll.clone(), move |index, _, _| {
            let row = &rows[index];
            let first = index == 0;
            let last = index + 1 == rows.len();
            div()
                .w_full()
                .h(px(row.height(first, last)))
                .flex()
                .flex_col()
                .when_some(row.heading.clone(), |el, title| {
                    el.child(
                        div()
                            .h(px(HEADER))
                            .px(px(12.))
                            .pt(px(5.))
                            .when(!first, |el| {
                                el.mt(px(GROUP_GAP)).border_t_1().border_color(theme.border)
                            })
                            .flex()
                            .items_center()
                            .text_size(sp(11.5))
                            .text_color(theme.text_secondary)
                            .child(div().truncate().child(title)),
                    )
                })
                .child(row.render(
                    &theme,
                    choose.clone(),
                    toggle_favorite.clone(),
                    &handle,
                    selected == Some(index),
                    highlight == Some(index),
                ))
                .into_any_element()
        })
        .size_full()
        .into_any_element()
    };

    let nav_next = actions.navigate.clone();
    let nav_prev = actions.navigate.clone();
    let nav_next_group = actions.navigate.clone();
    let nav_prev_group = actions.navigate.clone();
    let confirm = actions.confirm.clone();
    let favorite = actions.toggle_favorite_cursor.clone();
    let handle = popover.clone();
    div()
        .w(px(WIDTH))
        .h(px(picker.height + FOOTER + 2.))
        .rounded(px(15.))
        .overflow_hidden()
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.menu)
        .shadow_lg()
        .flex()
        .flex_col()
        .on_action(move |_: &SelectNextEntry, _, cx| nav_next("down", false, cx))
        .on_action(move |_: &SelectPreviousEntry, _, cx| nav_prev("up", false, cx))
        .on_action(move |_: &SelectNextTab, _, cx| nav_next_group("down", true, cx))
        .on_action(move |_: &SelectPreviousTab, _, cx| nav_prev_group("up", true, cx))
        .capture_key_down(move |event, window, cx| {
            let modifiers = event.keystroke.modifiers;
            if modifiers.secondary()
                && modifiers.number_of_modifiers() == 1
                && event.keystroke.key == "d"
            {
                window.prevent_default();
                cx.stop_propagation();
                favorite(cx);
            }
        })
        .on_action(move |_: &ConfirmEntry, window, cx| {
            confirm(window, cx);
            handle.close(window, cx);
            window.refresh();
        })
        .child(
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .overflow_hidden()
                .child(body)
                .child(scrollbar::vertical(&picker.scroll, &picker.scrollbar)),
        )
        .child(
            div()
                .h(px(FOOTER))
                .flex_none()
                .px(px(12.))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .child(div().flex_1().min_w_0().child(model_search)),
        )
        .into_any_element()
}

impl ModelRow {
    fn render(
        &self,
        theme: &Theme,
        choose: Rc<dyn Fn(ProviderKind, String, &mut Window, &mut App)>,
        pin: Rc<dyn Fn(ProviderKind, String, &mut App)>,
        handle: &ContextMenuHandle,
        selected: bool,
        highlighted: bool,
    ) -> impl IntoElement + use<> {
        let kind = self.provider;
        let id = self.id.clone();
        let pin_id = id.clone();
        let handle = handle.clone();
        div()
            .id(SharedString::from(format!("model-row-{}-{id}", kind.id())))
            .group("model-row")
            .mx(px(4.))
            .h(px(ROW))
            .rounded(px(10.))
            .pl(px(7.))
            .pr(px(3.))
            .border_1()
            .border_color(gpui::transparent_black())
            .flex()
            .items_center()
            .gap(px(8.))
            .cursor_default()
            .when(selected, |el| el.bg(theme.overlay_strong))
            .when(highlighted, |el| el.border_color(theme.focus_ring()))
            .hover(|el| el.bg(theme.overlay))
            .active(|el| el.opacity(0.85))
            .child(provider_mark(kind, 15., theme.text))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(sp(13.5))
                    .text_color(theme.text)
                    .child(self.name.clone()),
            )
            .child(
                div()
                    .id("favorite")
                    .size(px(26.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(!self.favorite && !highlighted, |el| {
                        el.opacity(0.).group_hover("model-row", |el| el.opacity(1.))
                    })
                    .hover(|el| el.bg(theme.overlay_strong))
                    .child(icon(
                        if self.favorite {
                            "icons/star-filled.svg"
                        } else {
                            "icons/star.svg"
                        },
                        14.,
                        if self.favorite {
                            theme.favorite
                        } else {
                            theme.text_secondary
                        },
                    ))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        pin(kind, pin_id.to_string(), cx);
                    }),
            )
            .on_click(move |_, window, cx| {
                choose(kind, id.to_string(), window, cx);
                handle.close(window, cx);
            })
    }
}

/// The picker's whole body when nothing can back a session: no agent CLI
/// found on this machine, and none left switched on.
///
/// The Settings button takes focus so Escape can still dismiss the panel.
fn model_picker_empty_state(
    theme: &Theme,
    focus: &FocusHandle,
    popover: ContextMenuHandle,
    raku: WeakEntity<Raku>,
) -> AnyElement {
    let click_popover = popover.clone();
    let click_raku = raku.clone();
    div()
        .w(px(WIDTH))
        .rounded(px(15.0))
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
                .focus_ring(theme)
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

#[cfg(test)]
mod tests {
    use super::*;
    use ProviderKind::{Claude, Codex, Pi};

    fn probe(provider: ProviderKind, ids: &[&str]) -> ProviderProbe {
        ProviderProbe {
            provider,
            installed: true,
            path: None,
            models: ids.iter().map(|id| ProviderModel::new(*id, *id)).collect(),
            agent_presets: Vec::new(),
        }
    }

    #[test]
    fn headings_and_models_fit_the_compact_menu() {
        let probes = [
            probe(Codex, &["c1", "c2"]),
            probe(Claude, &["a", "b", "c", "d", "e"]),
        ];
        let rows = grouped_models(&probes, &[], &[], None, "");
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[0].heading, Some(provider_heading(Claude)));
        assert_eq!(rows[5].heading, Some(provider_heading(Codex)));
        assert_eq!(rows.iter().filter(|row| row.heading.is_some()).count(), 2);
        let mut picker = ModelPicker::default();
        picker.replace(rows, Some(5), false, true);
        assert_eq!(picker.height, MAX_LIST_HEIGHT);
        assert_eq!(picker.cursor(), Some(5));
        picker.navigate("down", false);
        assert_eq!(picker.cursor(), Some(6));
        picker.navigate("up", true);
        assert_eq!(picker.cursor(), Some(0));
        picker.navigate("up", false);
        assert_eq!(picker.cursor(), Some(6));
        picker.navigate("down", true);
        assert_eq!(picker.cursor(), Some(0));
        picker.navigate("up", true);
        assert_eq!(picker.cursor(), Some(5));
    }

    #[test]
    fn disabled_and_missing_providers_are_filtered_even_for_favorites() {
        let mut missing = probe(Pi, &["absent"]);
        missing.installed = false;
        let probes = [probe(Claude, &["one"]), probe(Codex, &["two"]), missing];
        let pins = [FavoriteModel {
            provider: Claude,
            model: "one".into(),
        }];
        let rows = grouped_models(&probes, &pins, &[Claude], None, "");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, Codex);
        let rows = grouped_models(&probes, &pins, &[Claude], Some(Claude), "one");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].favorite);
        assert_eq!(rows[0].provider, Claude);
        assert!(picker_has_no_providers(&probes, &[], Some(Pi), true));
    }

    #[test]
    fn search_groups_interleaved_upstreams_and_matches_across_fields() {
        let mut pi = probe(Pi, &[]);
        pi.models = vec![
            ProviderModel::new("a/1", "Small").sub_provider("Alpha"),
            ProviderModel::new("b/1", "Small").sub_provider("Pi"),
            ProviderModel::new("a/2", "Large").sub_provider("Alpha"),
        ];
        let probes = [pi];
        let rows = grouped_models(&probes, &[], &[], None, "");
        assert_eq!(rows[0].heading.as_deref(), Some("Alpha · Pi"));
        assert_eq!(rows[1].id.as_ref(), "a/2");
        assert_eq!(rows[1].heading, None);
        assert_eq!(rows[2].heading.as_deref(), Some("Pi"));
        let rows = grouped_models(&probes, &[], &[], None, "  LARGE alpha a/  ");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].heading.as_deref(), Some("Alpha · Pi"));
    }

    #[test]
    fn pinning_preserves_keyboard_target_and_never_duplicates_models() {
        let probes = [probe(Claude, &["same", "second"]), probe(Codex, &["same"])];
        let mut picker = ModelPicker::default();
        picker.replace(
            grouped_models(&probes, &[], &[], None, ""),
            None,
            false,
            true,
        );
        picker.navigate("up", false);
        assert_eq!(picker.cursor(), Some(2));
        let pins = [
            FavoriteModel {
                provider: Codex,
                model: "same".into(),
            },
            FavoriteModel {
                provider: Claude,
                model: "second".into(),
            },
        ];
        picker.replace(
            grouped_models(&probes, &pins, &[], None, ""),
            None,
            false,
            false,
        );
        assert_eq!(picker.rows.len(), 3);
        assert_eq!(picker.cursor(), Some(0));
        assert_eq!(picker.rows[0].provider, Codex);
        assert!(picker.rows[0].favorite && picker.rows[1].favorite);
        assert!(picker.rows[1].heading.is_none());
        picker.replace(
            grouped_models(&probes, &pins, &[], None, "no match"),
            None,
            true,
            true,
        );
        assert_eq!(picker.cursor(), None);
        picker.navigate("down", true);
        assert_eq!(picker.cursor(), None);
    }
}
