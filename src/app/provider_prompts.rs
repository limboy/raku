//! Settings → Providers: the custom system prompt for a provider, and the
//! extra text for one of its models. The daemon resolves both at launch and
//! appends them after Raku's own instructions.

use super::*;
use raku_protocol::ProviderSystemPrompt;

/// Each prompt box holds four lines when empty and grows to ten before its
/// text scrolls inside the box; a fixed box let long prompts paint over the
/// rows below it.
const PROMPT_FIELD_MIN_HEIGHT: f32 = 84.0;
const PROMPT_FIELD_MAX_HEIGHT: f32 = 210.0;
/// The menu card's own width bounds.
const MENU_MIN_WIDTH: f32 = 176.0;
const MENU_MAX_WIDTH: f32 = 320.0;
/// Everything in a menu row besides its label: card and row padding on both
/// sides, the gap and check mark of the selected row, and the border.
const MENU_ROW_CHROME: f32 = 2.0 * (5.0 + 10.0) + 8.0 + 11.0 + 2.0;

/// The width a model menu needs for its widest label, at the menu's 13px
/// interface font. Medium weight on the selected row is allowed for by a
/// small margin rather than a second measurement.
fn menu_width_for<'a>(labels: impl Iterator<Item = &'a str>, cx: &App) -> Pixels {
    let text_system = cx.text_system();
    let font = cx
        .try_global::<crate::theme::Fonts>()
        .map(crate::theme::Fonts::interface_font)
        .unwrap_or_else(|| gpui::font(".SystemUIFont"));
    let font_id = text_system.resolve_font(&font);
    let widest = labels
        .map(|label| {
            label
                .chars()
                .filter_map(|ch| text_system.advance(font_id, px(13.0), ch).ok())
                .map(|advance| f32::from(advance.width))
                .sum::<f32>()
        })
        .fold(0.0, f32::max);
    px((widest * 1.05 + MENU_ROW_CHROME).clamp(MENU_MIN_WIDTH, MENU_MAX_WIDTH))
}

pub(super) struct ProviderPromptEditor {
    pub(super) provider_text: Entity<TextInput>,
    pub(super) model_text: Entity<TextInput>,
    /// The model whose text `model_text` edits, for the expanded provider.
    model: Option<String>,
    /// Text edits are applied in memory as they are typed and written once
    /// the editor is left; a save per keystroke would be a daemon round trip.
    dirty: bool,
}

impl ProviderPromptEditor {
    pub(super) fn new(window: &mut Window, cx: &mut App) -> Self {
        Self {
            provider_text: cx.new(|cx| prompt_input(window, cx)),
            model_text: cx.new(|cx| prompt_input(window, cx)),
            model: None,
            dirty: false,
        }
    }

    pub(super) fn look_up_at(
        &self,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        if self.model.is_some() {
            crate::app::components::look_up_text_inputs_at(
                &[&self.provider_text, &self.model_text],
                position,
                cx,
            )
        } else {
            crate::app::components::look_up_text_inputs_at(&[&self.provider_text], position, cx)
        }
    }

    pub(super) fn look_up_selection(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        if self.model.is_some() {
            crate::app::components::look_up_text_inputs_selection(
                &[&self.provider_text, &self.model_text],
                window,
                cx,
            )
        } else {
            crate::app::components::look_up_text_inputs_selection(
                &[&self.provider_text],
                window,
                cx,
            )
        }
    }
}

fn prompt_input(window: &mut Window, cx: &mut Context<TextInput>) -> TextInput {
    let mut input = TextInput::new(window, cx).multi_line().auto_height_within(
        px(PROMPT_FIELD_MIN_HEIGHT),
        px(PROMPT_FIELD_MAX_HEIGHT),
    );
    input.set_padding_x(px(10.0));
    input.set_auto_height_text_size(px(SMALL_UI_FONT_SIZE), cx);
    input
}

/// Drop whitespace-only text so an emptied field leaves no entry behind.
fn prune(prompts: &mut ProviderSystemPrompt) {
    prompts.models.retain(|_, text| !text.trim().is_empty());
    if prompts.prompt.trim().is_empty() {
        prompts.prompt.clear();
    }
}

impl Raku {
    /// Load the expanded provider's text into the editor, choosing the first
    /// model that has text of its own, else the catalog's first model.
    pub(super) fn load_provider_prompt_editor(
        &mut self,
        provider: ProviderKind,
        cx: &mut Context<Self>,
    ) {
        let prompts = self
            .state
            .provider_system_prompts
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        let catalog = self
            .provider_probe(provider)
            .map(|probe| {
                probe
                    .models
                    .iter()
                    .map(|model| model.id.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let model = catalog
            .iter()
            .find(|id| prompts.model_prompt(id).is_some())
            .or_else(|| prompts.models.keys().next())
            .or_else(|| catalog.first())
            .cloned();
        self.provider_prompts.dirty = false;
        let placeholder = tr!(
            "providers.system_prompt_placeholder",
            provider = provider.short_name()
        );
        self.provider_prompts.provider_text.update(cx, |input, cx| {
            input.set_content(prompts.prompt.clone(), cx);
            input.set_placeholder(placeholder, cx);
        });
        self.select_provider_prompt_model(provider, model, cx);
    }

    /// Point the model field at `model`, keeping any edit to the previous one.
    fn select_provider_prompt_model(
        &mut self,
        provider: ProviderKind,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.sync_provider_prompt_editor(cx);
        let text = model
            .as_deref()
            .and_then(|model| {
                self.state
                    .provider_system_prompts
                    .get(&provider)
                    .and_then(|prompts| prompts.models.get(model))
            })
            .cloned()
            .unwrap_or_default();
        let placeholder = model
            .as_deref()
            .map(|model| {
                tr!(
                    "providers.model_prompt_placeholder",
                    model = self.model_display_name(provider, Some(model))
                )
            })
            .unwrap_or_default();
        self.provider_prompts.model = model;
        self.provider_prompts.model_text.update(cx, |input, cx| {
            input.set_content(text, cx);
            input.set_placeholder(placeholder, cx);
        });
        cx.notify();
    }

    /// Apply the editor's text to the expanded provider in memory.
    pub(super) fn sync_provider_prompt_editor(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.expanded_provider_settings else {
            return;
        };
        let provider_text = self
            .provider_prompts
            .provider_text
            .read(cx)
            .content()
            .to_owned();
        let model_text = self
            .provider_prompts
            .model_text
            .read(cx)
            .content()
            .to_owned();
        let current = self
            .state
            .provider_system_prompts
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        let mut next = current.clone();
        next.prompt = provider_text;
        if let Some(model) = self.provider_prompts.model.clone() {
            next.models.insert(model, model_text);
        }
        prune(&mut next);
        if next == current {
            return;
        }
        if next.is_empty() {
            self.state.provider_system_prompts.remove(&provider);
        } else {
            self.state.provider_system_prompts.insert(provider, next);
        }
        self.provider_prompts.dirty = true;
    }

    /// Write pending prompt edits. Called wherever the editor is left. Idle
    /// runtimes are released so their next message relaunches with the new
    /// text; a busy one keeps its prompt until it next starts.
    pub(super) fn commit_provider_prompts(&mut self, cx: &mut Context<Self>) {
        self.sync_provider_prompt_editor(cx);
        if std::mem::take(&mut self.provider_prompts.dirty) {
            self.save();
            self.release_runtimes_for_agent_change();
        }
    }

    pub(super) fn render_provider_prompt_settings(
        &self,
        provider: ProviderKind,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let prompts = self.state.provider_system_prompts.get(&provider);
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
        // A model that has text but left the catalog stays reachable, so its
        // text can still be read and cleared.
        let orphaned = prompts
            .into_iter()
            .flat_map(|prompts| prompts.models.keys())
            .filter(|id| !models.iter().any(|(known, _)| known == *id))
            .map(|id| (id.clone(), id.clone()))
            .collect::<Vec<_>>();
        let options = models.into_iter().chain(orphaned).collect::<Vec<_>>();
        let has_prompt =
            |id: &str| prompts.is_some_and(|prompts| prompts.model_prompt(id).is_some());

        let selected = self.provider_prompts.model.clone();
        let selected_label = selected
            .as_deref()
            .map(|id| {
                options
                    .iter()
                    .find(|(known, _)| known == id)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| id.to_owned())
            })
            .unwrap_or_else(|| tr!("providers.no_models"));
        let handle = self.menu_handle("provider-prompt-model-selector", cx);
        let weak = cx.entity().downgrade();
        let menu_options = options
            .iter()
            .map(|(id, label)| {
                // The marker is words, not a tint alone.
                let label = if has_prompt(id) {
                    format!("{label}  ·  {}", tr!("providers.model_prompt_set"))
                } else {
                    label.clone()
                };
                (id.clone(), label)
            })
            .collect::<Vec<_>>();
        let menu_selected = selected.clone();
        // A virtualized menu cannot size itself, so it is sized from its
        // widest label; measured only while open.
        let menu_width = if handle.is_open() {
            menu_width_for(menu_options.iter().map(|(_, label)| label.as_str()), cx)
        } else {
            px(MENU_MIN_WIDTH)
        };
        let model_selector = crate::ui::menu::scrollable_dropdown_menu_with_priority(
            MenuChip::new("provider-prompt-model-selector")
                .label(selected_label)
                .outlined()
                .disabled(options.is_empty())
                .selected(handle.is_open()),
            "provider-prompt-model-selector-menu",
            &handle,
            MenuAlign::BelowLeft,
            1,
            menu_width,
            move |_| {
                menu_options
                    .iter()
                    .map(|(id, label)| {
                        let weak = weak.clone();
                        let id = id.clone();
                        let selected = menu_selected.as_deref() == Some(id.as_str());
                        MenuItem::new(label.clone(), move |_, cx| {
                            let id = id.clone();
                            let _ = weak.update(cx, |this, cx| {
                                this.select_provider_prompt_model(provider, Some(id), cx);
                            });
                        })
                        .selected(selected)
                    })
                    .collect()
            },
        );

        let heading = |title: String, description: String| {
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(sp(15.0))
                        .text_color(theme.text_tertiary)
                        .whitespace_normal()
                        .child(description),
                )
        };

        div()
            .mt(px(16.0))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(heading(
                tr!("providers.system_prompt"),
                tr!(
                    "providers.system_prompt_description",
                    provider = provider.short_name()
                ),
            ))
            .child(prompt_box(
                "provider-prompt-field",
                &self.provider_prompts.provider_text,
                theme,
                cx,
            ))
            .child(div().mt(px(11.0)).child(heading(
                tr!("providers.model_prompt"),
                tr!("providers.model_prompt_description"),
            )))
            .child(div().mt(px(3.0)).flex().child(model_selector))
            .when(selected.is_some(), |column| {
                column.child(prompt_box(
                    "provider-model-prompt-field",
                    &self.provider_prompts.model_text,
                    theme,
                    cx,
                ))
            })
    }
}

/// A bordered multi-line field around a self-sizing input. A press on the
/// box's padding still focuses it rather than reading as an outside click.
/// Tab reaches the input itself, which shows its caret when focused.
fn prompt_box(
    id: &'static str,
    input: &Entity<TextInput>,
    theme: Theme,
    cx: &mut Context<Raku>,
) -> Stateful<Div> {
    let focus = input.read(cx).focus();
    div()
        .id(id)
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            if !window.default_prevented() {
                window.focus(&focus, cx);
                window.prevent_default();
            }
        })
        .cursor_text()
        .w_full()
        .max_w(px(560.0))
        .mt(px(3.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.field)
        .child(input.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn emptied_text_leaves_no_entry() {
        let mut prompts = ProviderSystemPrompt {
            prompt: "  \n".into(),
            models: BTreeMap::from([("a".into(), " ".into()), ("b".into(), "keep".into())]),
        };
        prune(&mut prompts);
        assert_eq!(prompts.prompt, "");
        assert_eq!(prompts.models.len(), 1);
        assert_eq!(prompts.model_prompt("b"), Some("keep"));
        prompts.models.clear();
        assert!(prompts.is_empty());
    }
}
